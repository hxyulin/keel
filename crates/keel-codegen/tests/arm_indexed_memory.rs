//! Indexed accesses keep the effect in place and expose both address leaves
//! before allocation, including when every leaf needs a scratch reload.
#[path = "arm_indexed_memory/arm_address_chains.rs"]
mod arm_address_chains;
#[path = "arm_indexed_memory/arm_extended_address.rs"]
mod arm_extended_address;
#[allow(dead_code)]
#[path = "common/codegen.rs"]
mod codegen;

use codegen::{Case, EMPTY as SPILLED};
use keel_codegen::{
    OptionsSelector, SelectionOptions,
    regalloc::{AllocationTier, Pools},
};
use keel_ir::EntityRef;

#[test]
fn pairs_adjacent_accesses_with_folded_addresses() {
    use keel_codegen::{
        CodegenGoal, CodegenPipeline, EmissionOptions, Request, SelectionTier, Target,
    };

    let source = r#"
decl @take_pair(ptr byval {i64, i64}) cc(c)
func @pair(ptr) -> (ptr, ptr) cc(c) {
block0(v0: ptr):
 v1 = load.ptr trap_ub v0
 v2 = iconst.i64 8
 v3 = ptradd v0, v2
 v4 = load.ptr trap_ub v3
 return v1, v4
}
func @store_pair(ptr, i64, i64) cc(c) {
block0(v0: ptr, v1: i64, v2: i64):
 store trap_ub v1, v0
 v3 = iconst.i64 8
 v4 = ptradd v0, v3
 store trap_ub v2, v4
 return
}
func @store_zero_pair(ptr, i64) -> i64 cc(c) {
block0(v0: ptr, v1: i64):
 v2 = iconst.i64 0
 store trap_ub v2, v0
 v3 = iconst.i64 8
 v4 = ptradd v0, v3
 store trap_ub v1, v4
 return v2
}
func @descending(ptr) -> i64 cc(c) {
block0(v0: ptr):
 v1 = iconst.i64 512
 v2 = iconst.i64 504
 v3 = ptradd v0, v1
 v4 = ptradd v0, v2
 v5 = iconst.i64 0
 v6 = load.i64 trap_ub v3
 v7 = load.i64 trap_ub v4
 v8 = ptradd v0, v1
 v9 = ptradd v0, v2
 store trap_ub v7, v8
 store trap_ub v5, v9
 return v6
}
func @forward_pair(ptr) cc(c) {
block0(v0: ptr):
 call @take_pair(v0)
 return
}
func @copy_vectors(ptr, ptr) cc(c) {
block0(v0: ptr, v1: ptr):
 v2 = iconst.i64 16
 v3 = load.i8x16 trap_ub v1
 v4 = ptradd v1, v2
 v5 = load.i8x16 trap_ub v4
 store trap_ub v3, v0
 v6 = ptradd v0, v2
 store trap_ub v5, v6
 return
}
"#;
    for goal in [CodegenGoal::Size, CodegenGoal::Speed] {
        let mut options = EmissionOptions::default();
        options.goal = goal;
        options.pressure_schedule = goal == CodegenGoal::Speed;
        let request = Request::new(
            Target::Aarch64AppleDarwin,
            CodegenPipeline {
                selector: &SelectionTier::Full,
                allocator: &AllocationTier::Full,
            },
        )
        .emission(options);
        let module = codegen::parse(source);
        let text = request.text(&module).unwrap();
        let (_, stores) = text.split_once("\n_store_pair:\n").unwrap();
        let (stores, tail) = stores.split_once("\n_store_zero_pair:\n").unwrap();
        let (zero, tail) = tail.split_once("\n_descending:\n").unwrap();
        let (descending, tail) = tail.split_once("\n_forward_pair:\n").unwrap();
        let (call, vectors) = tail.split_once("\n_copy_vectors:\n").unwrap();
        assert!(call.contains("\tldp\tx0, x1,"), "{call}");
        assert!(stores.contains("\tstp\tx"), "{stores}");
        assert!(zero.contains("\tstp\txzr,"), "{zero}");
        // Move the lower word up and clear it at the limit of the pair offset.
        let (_, load) = descending.split_once("\tldp\t").expect(descending);
        let (low, _) = load.split_once(',').unwrap();
        assert!(
            descending.contains(&format!("\tstp\txzr, {low},")),
            "{descending}"
        );
        assert_eq!(descending.matches("#504]").count(), 2, "{descending}");
        // Vector pairs save instructions but not time.
        let paired = goal == CodegenGoal::Size;
        assert_eq!(vectors.contains("\tldp\tq"), paired, "{vectors}");
        assert_eq!(vectors.contains("\tstp\tq"), paired, "{vectors}");
        let program = request.program(&module).unwrap();
        assert_eq!(
            keel_asm::assemble_object(&text).unwrap(),
            keel_asm::assemble_program_object(&program, Default::default()).unwrap()
        );
        for flags in ["", "volatile "] {
            let module = codegen::parse(&source.replace("trap_ub ", flags));
            let text = request.text(&module).unwrap();
            assert_eq!(text.matches("\tldr\tx").count(), 4, "{text}");
            assert_eq!(text.matches("\tstr\tx").count(), 6, "{text}");
            assert_eq!(text.matches("\tldr\tq").count(), 2, "{text}");
            assert_eq!(text.matches("\tstr\tq").count(), 2, "{text}");
        }
    }
}

#[test]
fn words_that_a_store_writes_alone_load_alone_for_speed() {
    use keel_codegen::{
        CodegenGoal, CodegenPipeline, EmissionOptions, Request, SelectionTier, Target,
    };

    // A vector's capacity and length, and a push that writes the length.
    let push = |stores: &str| {
        format!(
            "func @f(ptr, i64) -> i64 cc(c) {{
block0(v0: ptr, v1: i64):
 v2 = iconst.i64 8
 v3 = ptradd v0, v2
 v4 = load.i64 trap_ub v0
 v5 = load.i64 trap_ub v3
 v6 = iadd v5, v1
 v7 = icmp.ult v5, v4
 brif v7, block1, block2
block1:
{stores} jump block2
block2:
 v8 = iadd v4, v5
 return v8
}}"
        )
    };
    let length = " store trap_ub v6, v3\n";
    let both = " store trap_ub v6, v0\n store trap_ub v6, v3\n";
    let other = " v9 = iconst.i64 16\n v10 = ptradd v0, v9\n store trap_ub v6, v10\n";
    let narrow = " v9 = trunc.i32 v6\n store trap_ub v9, v0\n";
    for (stores, alone) in [
        (length.to_owned(), true),
        (" store trap_ub v6, v0\n".to_owned(), true),
        // A store of two words at once is as slow for either load.
        (both.to_owned(), false),
        // The pair takes the first two of three words.
        (format!("{both}{other}"), false),
        (format!("{both} v11 = iadd v6, v1\n{length}"), true),
        // Another word is no reason to split these. Half of one is.
        (other.to_owned(), false),
        (String::new(), false),
        (narrow.to_owned(), true),
    ] {
        let module = codegen::parse(&push(&stores));
        for goal in [CodegenGoal::Size, CodegenGoal::Speed] {
            let mut options = EmissionOptions::default();
            options.goal = goal;
            options.pressure_schedule = goal == CodegenGoal::Speed;
            let text = Request::new(
                Target::Aarch64AppleDarwin,
                CodegenPipeline {
                    selector: &SelectionTier::Full,
                    allocator: &AllocationTier::Full,
                },
            )
            .emission(options)
            .text(&module)
            .unwrap();
            let paired = goal == CodegenGoal::Size || !alone;
            assert_eq!(text.contains("\tldp\tx"), paired, "{stores}\n{text}");
        }
    }
}

#[test]
fn size_pairs_consecutive_spill_reloads_in_parallel_copies() {
    use keel_codegen::{
        CodegenGoal, CodegenPipeline, EmissionOptions, Request, SelectionTier, Target,
    };

    let module = codegen::parse(
        r#"
func @swap(i64, i64) -> (i64, i64) cc(c) {
block0(v0: i64, v1: i64):
 return v1, v0
}
"#,
    );
    let mut emission = EmissionOptions::default();
    emission.goal = CodegenGoal::Size;
    let request = Request::new(
        Target::Aarch64AppleDarwin,
        CodegenPipeline {
            selector: &SelectionTier::Full,
            allocator: &AllocationTier::Full,
        },
    )
    .pools(&SPILLED)
    .emission(emission);
    let text = request.text(&module).unwrap();
    assert!(text.contains("\tstr\tx0,"), "{text}");
    assert!(text.contains("\tstr\tx1,"), "{text}");
    assert!(text.contains("\tldp\tx1, x0,"), "{text}");
    let program = request.program(&module).unwrap();
    assert_eq!(
        keel_asm::assemble_object(&text).unwrap(),
        keel_asm::assemble_program_object(&program, Default::default()).unwrap()
    );
}

#[test]
fn vector_constant_offsets_keep_effects_and_have_typed_object_parity() {
    for shape in keel_ir::VectorType::ALL_128 {
        let src = format!(
            "func @f(ptr,{shape}) -> {shape} cc(c) {{
block0(v0: ptr,v1: {shape}):
 v2 = iconst.i64 16
 v3 = ptradd v0,v2
 store v1,v3
 v4 = ptradd v0,v2
 v5 = load.{shape} v4
 return v5
}}"
        );
        for allocation in [AllocationTier::Fast, AllocationTier::Full] {
            for pools in [&SPILLED, &keel_codegen::aarch64::REGISTERS] {
                let (text, _) = compile(
                    &src,
                    SelectionOptions {
                        trees: true,
                        folded_operands: true,
                        register_hints: true,
                        covers: keel_codegen::cover::CoverSet::ALL,
                    },
                    allocation,
                    pools,
                );
                assert_eq!(
                    text.lines().filter(|line| line.contains(", #16]")).count(),
                    2,
                    "{text}"
                );
                // The epilogue's own `add` releases a 16-byte frame.
                assert!(
                    !text.lines().any(|line| line.contains("\tadd\t")
                        && line.ends_with("#16")
                        && !line.contains("\tadd\tsp, sp, ")),
                    "{text}"
                );
            }
        }
    }
}

/// A store and a load, each at its own address `offset` bytes after the pointer.
fn constant_offset(name: &str, ty: &str, offset: i64) -> String {
    format!(
        "func @{name}(ptr, {ty}) -> {ty}{} cc(c) {{
block0(v0: ptr, v1: {ty}):
 v2 = iconst.i64 {offset}
 v3 = ptradd v0, v2
 store v1, v3
 v4 = ptradd v0, v2
 v5 = load.{ty} v4
 return v5
}}\n",
        if matches!(ty, "i8" | "i16") {
            " uext"
        } else {
            ""
        }
    )
}

#[test]
fn signed_nine_bit_offsets_fold_for_every_width() {
    for ty in ["i8", "i16", "i32", "i64", "ptr", "f32", "f64", "i8x16"] {
        for (offset, folds) in [(-257, false), (-256, true), (-1, true), (255, true)] {
            for pools in [&SPILLED, &keel_codegen::aarch64::REGISTERS] {
                let (text, _) = compile(
                    &constant_offset("f", ty, offset),
                    SelectionOptions::ALL,
                    AllocationTier::Full,
                    pools,
                );
                let folded = text.matches(&format!(", #{offset}]")).count();
                assert_eq!(folded, if folds { 2 } else { 0 }, "{ty} {offset}\n{text}");
            }
        }
    }
}

fn source(ty: &str, shift: i64) -> String {
    format!(
        "func @f(ptr, i64, {ty}) -> {ty}{} cc(c) {{
block0(v0: ptr, v1: i64, v2: {ty}):
 v3 = iconst.i64 {shift}
 v4 = shl v1, v3
 v5 = ptradd v0, v4
 store v2, v5
 v6 = ptradd v0, v4
 v7 = load.{ty} v6
 return v7
}}",
        if matches!(ty, "i8" | "i16") {
            " uext"
        } else {
            ""
        }
    )
}

fn compile(
    src: &str,
    options: SelectionOptions,
    alloc: AllocationTier,
    pools: &Pools,
) -> (String, Vec<u8>) {
    let m = codegen::parse(src);
    let out = Case::aarch64(&m)
        .selector(&OptionsSelector(options))
        .allocator(&alloc)
        .pools(pools)
        .compile();
    (out.text, out.object)
}

#[test]
fn scalar_widths_all_selection_options_and_allocators_have_object_parity() {
    for (ty, scale) in [
        ("i8", 0),
        ("i16", 1),
        ("i32", 2),
        ("i64", 3),
        ("f32", 2),
        ("f64", 3),
        ("ptr", 3),
    ] {
        // Separate shifts give each access a single-use producer to consume.
        for shift in [scale, scale + 64, scale - 64] {
            let src = source(ty, shift)
                .replace("v6 = ptradd v0, v4", "v8 = shl v1, v3\n v6 = ptradd v0, v8");
            for allocation in [AllocationTier::Fast, AllocationTier::Full] {
                for pools in [&SPILLED, &keel_codegen::aarch64::REGISTERS] {
                    for bits in 0..8 {
                        let options = SelectionOptions {
                            trees: bits & 1 != 0,
                            folded_operands: bits & 2 != 0,
                            register_hints: bits & 4 != 0,
                            covers: keel_codegen::cover::CoverSet::ALL,
                        };
                        let (text, _) = compile(&src, options, allocation, pools);
                        let indexed = text
                            .lines()
                            .filter(|l| l.contains("[x") && l.contains(", lsl #"))
                            .count();
                        assert_eq!(indexed, if options.trees { 2 } else { 0 }, "{text}");
                        if options.trees {
                            assert!(!text.contains("\tlsl\t"), "{text}");
                            assert!(text.contains(&format!(", lsl #{scale}]")), "{text}");
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn shared_shifts_fold_when_every_access_can_scale_the_index() {
    let (text, _) = compile(
        &source("i64", 3),
        SelectionOptions::ALL,
        AllocationTier::Full,
        &SPILLED,
    );
    assert!(!text.contains("\tlsl\t"), "{text}");
    assert_eq!(text.matches(", lsl #3]").count(), 2, "{text}");
}

#[test]
fn selected_operands_include_both_leaves_and_repeated_store_value() {
    use keel_codegen::select::{Selection, Target};
    let src = source("i64", 3).replace("store v2, v5", "store v1, v5");
    let m = keel_ir::parse(&src).unwrap();
    let f = &m.functions[0];
    let block = f.blocks().next().unwrap();
    let insts = f.block_insts(block);
    let params = f.block_params(block);
    let plan = Selection::compute_with_options(f, Target::Aarch64, SelectionOptions::ALL);
    assert!(plan.covered(insts[2]));
    // Both addresses consume the shared shift.
    assert!(plan.covered(insts[1]));
    assert_eq!(
        plan.operands(f, insts[3]),
        vec![params[1], params[0], params[1]]
    );
}

#[test]
fn one_address_folds_into_both_accesses_across_a_block_edge() {
    for (ty, scale) in [("i64", 3), ("i8x16", 4)] {
        let original = source(ty, scale);
        let src = original
            .replace("v6 = ptradd v0, v4\n ", "jump block1\nblock1:\n ")
            .replace(&format!("load.{ty} v6"), &format!("load.{ty} v5"));
        let (text, _) = compile(&src, SelectionOptions::ALL, AllocationTier::Full, &SPILLED);
        assert_eq!(
            text.matches(&format!(", lsl #{scale}]")).count(),
            2,
            "{text}"
        );
    }
}

#[test]
fn shared_cross_block_address_checks_every_call_boundary() {
    let src = "decl @clobber()
func @f(ptr, i64, i64) -> i64 {
block0(v0: ptr, v1: i64, v2: i64):
 call @clobber()
 v3 = ptradd v0, v1
 jump block1
block1:
 jump block2
block2:
 store v2, v3
 v4 = load.i64 v3
 return v4
}";
    for (case, folds) in [
        (src.to_owned(), true),
        // The first access has a clear path, but the second crosses a call.
        (
            src.replace("v4 = load", "call @clobber()\n v4 = load"),
            false,
        ),
        // A backedge can make the end of the block part of the live range.
        (
            src.replace(
                "return v4",
                "call @clobber()\n brif v2, block2, block3\nblock3:\n return v4",
            ),
            false,
        ),
    ] {
        use keel_codegen::select::{Selection, Target};
        let m = codegen::parse(&case);
        let f = &m.functions[0];
        let address = f.block_insts(f.entry_block().unwrap())[1];
        let plan = Selection::compute_with_options(f, Target::Aarch64, SelectionOptions::ALL);
        assert_eq!(plan.covered(address), folds, "{case}");
    }
}

#[test]
fn shared_extensions_fold_into_scaled_addresses() {
    for (extension, index) in [("sext", "sxtw"), ("uext", "uxtw")] {
        let src = source("i64", 3)
            .replace("ptr, i64, i64", "ptr, i32, i64")
            .replace("v1: i64", "v1: i32")
            .replace(
                "v4 = shl v1, v3",
                &format!("v8 = {extension}.i64 v1\n v4 = shl v8, v3"),
            );
        let (text, _) = compile(&src, SelectionOptions::ALL, AllocationTier::Full, &SPILLED);
        assert_eq!(text.matches(&format!(", {index} #3]")).count(), 2, "{text}");
        assert!(!text.contains("\tsxtw\t"), "{text}");
    }
}

#[test]
fn escaping_addresses_and_addresses_used_after_calls_remain_materialized() {
    let original = source("i64", 3);
    let shared = original
        .replace("v6 = ptradd v0, v4\n ", "")
        .replace("load.i64 v6", "load.i64 v5");
    for src in [
        shared.replace("load.i64", "atomic_load.i64 acquire"),
        shared.replace("store v2, v5", "v8 = ptrtoint.i64 v5\n store v8, v5"),
        format!(
            "decl @clobber()\n{}",
            shared.replace("store v2, v5", "call @clobber()\n store v2, v5",)
        ),
        format!(
            "decl @clobber()\n{}",
            shared.replace(
                "store v2, v5",
                "jump block1\nblock1:\n call @clobber()\n jump block2\nblock2:\n store v2, v5",
            )
        ),
    ] {
        let (text, _) = compile(&src, SelectionOptions::ALL, AllocationTier::Full, &SPILLED);
        assert!(text.contains("\tadd\t"), "{text}");
        assert!(!text.contains(", lsl #3]"), "{text}");
    }
}

#[test]
fn debug_boundaries_and_nonmatching_scale_preserve_the_shift() {
    let original =
        source("i64", 2).replace("v6 = ptradd v0, v4", "v8 = shl v1, v3\n v6 = ptradd v0, v8");
    let (text, _) = compile(
        &original,
        SelectionOptions::ALL,
        AllocationTier::Full,
        &SPILLED,
    );
    assert_eq!(text.matches("\tlsl\t").count(), 2, "{text}");
    for (located_address, located_load, expected) in [
        (true, false, false),
        (true, true, true),
        (false, true, true),
    ] {
        let src = source("i64", 3);
        let mut m = keel_ir::parse(&src).unwrap();
        let f = &mut m.functions[0];
        let block = f.blocks().next().unwrap();
        let insts = f.block_insts(block).to_vec();
        let loc = keel_ir::SourceLoc {
            file: keel_ir::SourceFile::new(0),
            line: 2,
            col: 1,
            scope: None,
        };
        if located_address {
            f.set_inst_loc(insts[4], Some(loc));
        }
        if located_load {
            f.set_inst_loc(insts[5], Some(loc));
        }
        let plan = keel_codegen::select::Selection::compute_with_options(
            f,
            keel_codegen::select::Target::Aarch64,
            SelectionOptions::ALL,
        );
        assert_eq!(plan.covered(insts[4]), expected);
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn native_load_store_oracle_including_spilled_address_and_value() {
    use std::{fs, process::Command};
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(format!(
        "../../target/runtime-codegen-20261020/native-indexed-{}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let mut src = String::new();
    let mut c = String::from("#include <stdint.h>\n#include <string.h>\n");
    let mut body = String::from("int main(void) {\n");
    for (ty, cty, scale) in [
        ("i8", "uint8_t", 0),
        ("i16", "uint16_t", 1),
        ("i32", "uint32_t", 2),
        ("i64", "uint64_t", 3),
        ("f32", "float", 2),
        ("f64", "double", 3),
        ("ptr", "void*", 3),
    ] {
        let name = format!("f_{ty}");
        let ir = source(ty, scale).replace("@f(", &format!("@{name}("));
        src.push_str(&ir);
        src.push('\n');
        c.push_str(&format!("extern {cty} {name}(void*, int64_t, {cty});\n"));
        src.push_str(&constant_offset(&format!("near_{ty}"), ty, -3));
        c.push_str(&format!("extern {cty} near_{ty}(void*, {cty});\n"));
        let value = match ty {
            "ptr" => "(void*)&a[0]",
            "f32" | "f64" => "(i * 1.25 - 80.5)",
            _ => "(UINT64_C(0xfedcba9876543210) ^ ((uint64_t)i * 123456789))",
        };
        body.push_str(&format!("{{ {cty} a[257]; memset(a, 0x55, sizeof(a)); for (int i=-128;i<=128;i++) {{ {cty} v=({cty}){value}; {cty} got={name}(&a[128], i, v); if (memcmp(&got,&v,sizeof(v)) || memcmp(&a[i+128],&v,sizeof(v))) return 1; got=near_{ty}(&a[128], v); if (memcmp(&got,&v,sizeof(v)) || memcmp((char*)&a[128]-3,&v,sizeof(v))) return 3; }} }}\n"));
    }
    body.push_str("return 0; }\n");
    c.push_str(&body);
    // Address leaves must survive a call between their original definition
    // and the memory effect. The store also reads the index as its value.
    src.push_str(&format!(
        "decl @clobber()\n{}",
        source("i64", 3)
            .replace("@f(", "@crossing(")
            .replace("store v2, v5", "call @clobber()\n store v1, v5")
    ));
    c = c.replace("int main(void)", "extern uint64_t crossing(void*, int64_t, uint64_t);\nvoid clobber(void) { __asm__ volatile(\"\" ::: \"x9\", \"x10\", \"x11\", \"x12\", \"x13\", \"x14\", \"x15\"); }\nint main(void)");
    c = c.replace("return 0; }", "{ uint64_t a[257]; for(int i=-128;i<=128;i++) { uint64_t got=crossing(&a[128],i,0); if(got!=(uint64_t)(int64_t)i || a[i+128]!=got) return 2; } } return 0; }");
    fs::write(dir.join("driver.c"), c).unwrap();
    for allocation in [AllocationTier::Fast, AllocationTier::Full] {
        for pools in [&SPILLED, &keel_codegen::aarch64::REGISTERS] {
            let (text, object) = compile(&src, SelectionOptions::ALL, allocation, pools);
            fs::write(dir.join("test.s"), text).unwrap();
            let output = Command::new("clang")
                .arg("-c")
                .arg(dir.join("test.s"))
                .arg("-o")
                .arg(dir.join("clang.o"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            use object::{Object, ObjectSection};
            let clang_object = fs::read(dir.join("clang.o")).unwrap();
            let text_bytes = |bytes: &[u8]| {
                object::File::parse(bytes)
                    .unwrap()
                    .section_by_name("__text")
                    .unwrap()
                    .data()
                    .unwrap()
                    .to_vec()
            };
            assert_eq!(text_bytes(&object), text_bytes(&clang_object));
            fs::write(dir.join("test.o"), object).unwrap();
            let output = Command::new("clang")
                .arg("-O2")
                .arg(dir.join("driver.c"))
                .arg(dir.join("test.o"))
                .arg("-o")
                .arg(dir.join("test"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(Command::new(dir.join("test")).status().unwrap().success());
        }
    }
}
