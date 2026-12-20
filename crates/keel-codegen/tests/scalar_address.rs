//! Memory address selection must remove an address definition, not move an effect.
use keel_codegen::{SelectionOptions, Target, compile_with_options};

fn source(ty: &str, offset: i64, tail: &str) -> String {
    let ret = if matches!(ty, "i8" | "i16") {
        "i64"
    } else {
        ty
    };
    let tail = if matches!(ty, "i8" | "i16") {
        tail.replace("return v3", "v9 = uext.i64 v3\n return v9")
            .replace("return v5", "v9 = uext.i64 v5\n return v9")
    } else {
        tail.to_owned()
    };
    format!(
        "func @f(ptr) -> {ret} {{
block0(v0: ptr):
 v1 = iconst.i64 {offset}
 v2 = ptradd v0, v1
 v3 = load.{ty} v2
 {tail}
}}"
    )
}
fn output(src: &str, target: Target, options: SelectionOptions) -> String {
    let module = keel_ir::parse(src).unwrap();
    keel_ir::verify_module(&module).unwrap();
    compile_with_options(&module, target, options).unwrap()
}
fn instruction_count(asm: &str, mnemonic: &str) -> usize {
    asm.lines()
        .filter(|l| l.trim_start().starts_with(&format!("{mnemonic}\t")))
        .count()
}
#[test]
fn displacement_limits_and_selection_tiers() {
    for target in [Target::Aarch64AppleDarwin, Target::X86_64LinuxGnu] {
        for (ty, offset, arm_matches) in [
            ("i8", 8, true),
            ("i8", 4095, true),
            ("i8", 4096, false),
            ("i16", 8190, true),
            ("i16", 8192, false),
            ("i32", 16380, true),
            ("i32", 16384, false),
            ("i64", 32760, true),
            ("ptr", 32760, true),
            ("ptr", 32768, false),
            ("i64", 32768, false),
            ("i64", 7, true),
            ("i64", 255, true),
            ("i64", 257, false),
            ("i8", -1, true),
            ("i64", -256, true),
            ("i64", -257, false),
            ("i8", -2147483648, false),
            ("i8", -2147483649, false),
            ("i8", 2147483648, false),
        ] {
            let src = source(ty, offset, "return v3");
            let baseline = output(&src, target, SelectionOptions::default());
            for trees in [false, true] {
                for folded_operands in [false, true] {
                    for register_hints in [false, true] {
                        let selected = output(
                            &src,
                            target,
                            SelectionOptions {
                                trees,
                                folded_operands,
                                register_hints,
                                covers: keel_codegen::cover::CoverSet::ALL,
                            },
                        );
                        let matches = trees
                            && if target == Target::Aarch64AppleDarwin {
                                arm_matches
                            } else {
                                i32::try_from(offset).is_ok()
                            };
                        // The original ptradd is one add or subtraction.
                        let adds = |asm| ["add", "sub"].map(|op| instruction_count(asm, op));
                        assert_eq!(
                            adds(&selected).iter().sum::<usize>() + usize::from(matches),
                            adds(&baseline).iter().sum::<usize>(),
                            "{target:?} {ty} {offset}\n{selected}"
                        );
                    }
                }
            }
        }
    }
}
#[test]
fn shared_and_cross_block_displacements_fold() {
    let shared = source("i8", 8, "v4 = load.i8 v2\n v5 = iadd v3, v4\n return v5");
    let cross =
        source("i8", 8, "return v3").replace("v3 = load", "jump block1\nblock1:\n v3 = load");
    for target in [Target::Aarch64AppleDarwin, Target::X86_64LinuxGnu] {
        for src in [&shared, &cross] {
            let selected = output(src, target, SelectionOptions::ALL);
            let baseline = output(src, target, SelectionOptions::default());
            assert_eq!(
                instruction_count(&selected, "add") + 1,
                instruction_count(&baseline, "add"),
                "{selected}"
            );
        }
    }
}

#[test]
fn aarch64_folds_a_shared_displacement_only_when_every_use_encodes_it() {
    let update = |offset: i64, tail: &str| {
        format!(
            "decl @sink(ptr)
func @f(ptr, f64) {{
 ss0 = stack_slot 32, align 8
block0(v0: ptr, v1: f64):
 v2 = iconst.i64 {offset}
 v3 = ptradd v0, v2
 v4 = load.f64 v3
 v5 = fmul v4, v1
 store v5, v3
{tail} return
}}"
        )
    };
    let adds = |src: &str| {
        let selected = output(src, Target::Aarch64AppleDarwin, SelectionOptions::ALL);
        let baseline = output(src, Target::Aarch64AppleDarwin, SelectionOptions::default());
        let count = |asm: &str| instruction_count(asm, "add");
        (count(&baseline) - count(&selected), selected)
    };
    // The load and the store both address the element from the base.
    let (folded, text) = adds(&update(8, ""));
    assert_eq!(folded, 1, "{text}");
    assert_eq!(text.matches(", #8]").count(), 2, "{text}");
    // A call takes the address as a value, so it needs a register anyway.
    let (folded, text) = adds(&update(8, " call @sink(v3)\n"));
    assert_eq!(folded, 0, "{text}");
    // A byte access reaches offset 260. A doubleword access does not: 260
    // is neither a multiple of eight nor within the unscaled range.
    let (folded, text) = adds(&update(260, " v6 = load.i8 v3\n store v6, v0\n"));
    assert_eq!(folded, 0, "{text}");
    // The scaled form ends at 4,095 doublewords and the unscaled one at
    // -256. One step past either, a register takes the address.
    for (offset, folds) in [(32760, true), (32768, false), (-256, true), (-257, false)] {
        let text = output(
            &update(offset, ""),
            Target::Aarch64AppleDarwin,
            SelectionOptions::ALL,
        );
        let named = text.matches(&format!(", #{offset}]")).count();
        assert_eq!(named, if folds { 2 } else { 0 }, "{offset}\n{text}");
        let computed = text
            .lines()
            .map(str::trim_start)
            .filter(|l| (l.starts_with("add\t") || l.starts_with("sub\t")) && !l.contains("sp"))
            .count();
        assert_eq!(computed, usize::from(!folds), "{offset}\n{text}");
    }
    // Three uses, and a stack slot as the base.
    let (folded, text) = adds(&update(16, " v6 = load.i64 v3\n store v6, v0\n"));
    assert_eq!(folded, 1, "{text}");
    let slot = update(16, "")
        .replace("ptradd v0, v2", "ptradd v9, v2")
        .replace(" v2 = iconst", " v9 = stack_addr ss0\n v2 = iconst");
    // Each access names the field from the stack pointer, so the slot's
    // address is not computed either.
    let (folded, text) = adds(&slot);
    assert_eq!(folded, 2, "{text}");
    assert_eq!(text.matches("[sp, #16]").count(), 2, "{text}");
}

#[test]
fn aarch64_addresses_the_fields_of_a_slot_from_the_stack_pointer() {
    // Four fields of one slot, the last two read back. With `escape`, a
    // call also takes the slot's address.
    let fields = |last: i64, escape: &str| {
        format!(
            "decl @sink(ptr)
func @f(i64, f64) -> i64 {{
 ss0 = stack_slot 40000, align 8
block0(v0: i64, v1: f64):
 v2 = stack_addr ss0
 store v0, v2
 v3 = iconst.i64 8
 v4 = ptradd v2, v3
 store v1, v4
 v5 = iconst.i64 16
 v6 = ptradd v2, v5
 store v0, v6
 v7 = iconst.i64 {last}
 v8 = ptradd v2, v7
 store v0, v8
{escape} v9 = load.i64 v6
 v10 = load.i64 v8
 v11 = iadd v9, v10
 return v11
}}"
        )
    };
    let compiled = |last, escape| {
        let asm = output(
            &fields(last, escape),
            Target::Aarch64AppleDarwin,
            SelectionOptions::ALL,
        );
        let based = asm
            .lines()
            .map(str::trim_start)
            .filter(|l| (l.starts_with("str\t") || l.starts_with("ldr\t")) && l.contains("[sp, #"))
            .count();
        let computed = asm
            .lines()
            .map(str::trim_start)
            .filter(|l| l.starts_with("add\tx") && l.contains(", sp, #"))
            .count();
        (based, computed, asm)
    };
    // Every access names its field from the stack pointer, and nothing
    // computes the slot's address.
    let (based, computed, asm) = compiled(24, "");
    assert_eq!((based, computed), (6, 0), "{asm}");
    // The call needs the address in a register. The accesses do not.
    let (based, computed, asm) = compiled(24, " call @sink(v2)\n");
    assert_eq!((based, computed), (6, 1), "{asm}");
    // A doubleword access encodes a multiple of eight up to 32,760. Past
    // that, or at an odd offset outside the unscaled range, the field's
    // address is computed from the slot's.
    let (based, computed, asm) = compiled(32760, "");
    assert_eq!((based, computed), (6, 0), "{asm}");
    for last in [32768, 4001] {
        let (based, computed, asm) = compiled(last, "");
        assert_eq!((based, computed), (4, 1), "{last}\n{asm}");
    }
}

#[test]
fn aarch64_names_a_slot_field_from_the_stack_pointer_only_in_the_scaled_form() {
    // The second slot starts eight bytes above the stack pointer. Selection
    // accepts each field's offset from the slot. Whether the access can name
    // the field from the stack pointer depends on the sum.
    let field = |offset: i64| {
        format!(
            "func @f(i64) -> i64 {{
 ss0 = stack_slot 8, align 8
 ss1 = stack_slot 40000, align 8
block0(v0: i64):
 v1 = stack_addr ss0
 store v0, v1
 v2 = stack_addr ss1
 v3 = iconst.i64 {offset}
 v4 = ptradd v2, v3
 store v0, v4
 v5 = load.i64 v4
 v6 = load.i64 v1
 v7 = iadd v5, v6
 return v7
}}"
        )
    };
    for (offset, based) in [
        (8, true),
        // The sum is no multiple of the doubleword that the access scales by.
        (4, false),
        (32752, true),
        // The sum is 4,096 doublewords, one past the largest immediate.
        (32760, false),
    ] {
        let asm = output(
            &field(offset),
            Target::Aarch64AppleDarwin,
            SelectionOptions::ALL,
        );
        let named = asm.matches(&format!("[sp, #{}]", offset + 8)).count();
        assert_eq!(named, if based { 2 } else { 0 }, "{offset}\n{asm}");
        // Otherwise one `add` builds the slot's address for both accesses.
        let computed = asm
            .lines()
            .map(str::trim_start)
            .filter(|l| l.starts_with("add\tx") && l.ends_with(", sp, #8"))
            .count();
        assert_eq!(computed, usize::from(!based), "{offset}\n{asm}");
    }
}

#[test]
fn x86_combines_an_extended_scaled_index_with_a_displacement() {
    let src = "func @f(ptr, i32) -> i32 {
block0(v0: ptr, v1: i32):
 v2 = sext.i64 v1
 v3 = iconst.i64 2
 v4 = shl v2, v3
 v5 = ptradd v0, v4
 jump block1
block1:
 v6 = iconst.i64 12
 v7 = ptradd v5, v6
 v8 = load.i32 v7
 return v8
}";
    let asm = output(src, Target::X86_64LinuxGnu, SelectionOptions::ALL);
    assert_eq!(instruction_count(&asm, "lea"), 0, "{asm}");
    assert_eq!(instruction_count(&asm, "movsxd"), 1, "{asm}");
    assert!(
        asm.lines()
            .any(|line| line.contains("dword ptr [") && line.contains(" * 4 + 12]")),
        "{asm}"
    );
}

#[test]
fn x86_folds_a_single_use_field_offset_before_a_scaled_index() {
    use keel_codegen::select::{Selection, Target as SelectTarget};
    let src = "func @f(ptr, i64) -> i64 {
block0(v0: ptr, v1: i64):
 v2 = iconst.i64 32
 v3 = ptradd v0, v2
 v4 = iconst.i64 3
 v5 = shl v1, v4
 v6 = ptradd v3, v5
 v7 = load.i64 v6
 return v7
}";
    let asm = output(src, Target::X86_64LinuxGnu, SelectionOptions::ALL);
    assert_eq!(instruction_count(&asm, "lea"), 0, "{asm}");
    assert!(asm.contains(" * 8 + 32]"), "{asm}");

    for (offset, shared, folded) in [
        (i64::from(i32::MIN), false, true),
        (i64::from(i32::MAX), false, true),
        (i64::from(i32::MIN) - 1, false, false),
        (i64::from(i32::MAX) + 1, false, false),
        (32, true, false),
    ] {
        let mut src = src.replace("iconst.i64 32", &format!("iconst.i64 {offset}"));
        if shared {
            src = src.replace("return v7", "store v7, v3\n return v7");
        }
        let module = keel_ir::parse(&src).unwrap();
        keel_ir::verify_module(&module).unwrap();
        let f = &module.functions[0];
        let insts = f.block_insts(f.blocks().next().unwrap());
        let selection =
            Selection::compute_with_options(f, SelectTarget::X86, SelectionOptions::ALL);
        assert_eq!(selection.covered(insts[1]), folded, "{src}");
        assert!(selection.covered(insts[4]), "{src}");
    }
}

#[test]
fn x86_folds_all_uses_of_a_simple_index_but_keeps_shared_complex_addresses() {
    let src = "func @f(ptr, i64, i64) -> i64 {
block0(v0: ptr, v1: i64, v2: i64):
 INDEX
 v3 = load.i64 volatile v4
 store volatile v2, v4
 return v3
}";
    let asm = |index: &str| {
        output(
            &src.replace("INDEX", index),
            Target::X86_64LinuxGnu,
            SelectionOptions::ALL,
        )
    };
    let simple = asm("v4 = ptradd v0, v1");
    assert_eq!(instruction_count(&simple, "lea"), 0, "{simple}");
    assert_eq!(simple.matches(" * 1]").count(), 2, "{simple}");
    let scaled = |shift| {
        asm(&format!(
            "v5 = iconst.i64 {shift}\n v6 = shl v1, v5\n v4 = ptradd v0, v6"
        ))
    };
    for shift in [3, 67] {
        let complex = scaled(shift);
        assert_eq!(instruction_count(&complex, "lea"), 1, "{complex}");
        assert_eq!(complex.matches(" * 8]").count(), 1, "{complex}");
    }
    assert_eq!(scaled(64).matches(" * 1]").count(), 2);
    assert_eq!(instruction_count(&scaled(4), "shl"), 1);
}
#[test]
fn x86_reads_a_null_base_that_the_store_also_folds_as_its_immediate() {
    // The store folds the null pointer as an immediate and takes the base
    // and the index of its address as operands. The base is the same null,
    // read from a register, so its definition stays.
    let src = "func @f(i64) {
block0(v0: i64):
 v1 = iconst.i64 0
 v2 = inttoptr.ptr v1
 v3 = iconst.i64 3
 v4 = shl v0, v3
 v5 = ptradd v2, v4
 v6 = iconst.i64 16
 v7 = ptradd v5, v6
 store v2, v7
 return
}";
    let module = keel_ir::parse(src).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let pipeline = keel_codegen::CodegenPipeline {
        selector: &keel_codegen::SelectionTier::Full,
        allocator: &keel_codegen::regalloc::AllocationTier::Bounded,
    };
    let mut emission = keel_codegen::EmissionOptions::default();
    emission.pressure_schedule = true;
    let asm = keel_codegen::Request::new(Target::X86_64LinuxGnu, pipeline)
        .emission(emission)
        .text(&module)
        .unwrap();
    assert_eq!(asm.matches(" * 8 + 16], ").count(), 1, "{asm}");
    assert_eq!(instruction_count(&asm, "xor"), 1, "{asm}");
}
#[test]
fn x86_keeps_addresses_that_escape_or_are_hoisted_outside_a_loop() {
    let escaped = "decl @g(ptr)
func @f(ptr, i64) -> i64 {
block0(v0: ptr, v1: i64):
 v2 = ptradd v0, v1
 v3 = load.i64 v2
 call @g(v2)
 return v3
}";
    let hoisted = "func @f(ptr, i64, i8) -> i64 {
block0(v0: ptr, v1: i64, v2: i8):
 v3 = iconst.i64 3
 v4 = shl v1, v3
 v5 = ptradd v0, v4
 jump block1
block1:
 v6 = load.i64 volatile v5
 brif v2, block1, block2
block2:
 return v6
}";
    let asm = output(escaped, Target::X86_64LinuxGnu, SelectionOptions::ALL);
    let load = asm
        .lines()
        .find(|line| line.contains("qword ptr ["))
        .unwrap();
    assert!(!load.contains(" + "), "{asm}");
    let asm = output(hoisted, Target::X86_64LinuxGnu, SelectionOptions::ALL);
    let (entry, body) = asm.split_once(".Lf_block1:").unwrap();
    assert!(entry.contains(" * 8]") && !body.contains(" * 8]"), "{asm}");
}

#[test]
fn narrow_load_sign_extension_is_preserved() {
    for ty in ["i8", "i16"] {
        let src = source(ty, 8, "v4 = sext.i64 v3\n return v4").replacen(
            &format!("-> {ty}"),
            "-> i64",
            1,
        );
        for target in [Target::Aarch64AppleDarwin, Target::X86_64LinuxGnu] {
            let selected = output(&src, target, SelectionOptions::ALL);
            let baseline = output(&src, target, SelectionOptions::default());
            let op = if target == Target::Aarch64AppleDarwin {
                if ty == "i8" { "ldrsb" } else { "ldrsh" }
            } else {
                "movsx"
            };
            assert_eq!(
                instruction_count(&selected, op),
                instruction_count(&baseline, op),
                "{selected}"
            );
            assert!(instruction_count(&selected, op) > 0, "{selected}");
        }
    }
}

const BOOLEAN: &str = "func @f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
 v2 = icmp.slt v0, v1
 v3 = uext.i32 v2
 v4 = iconst.i32 0
 v5 = icmp.ne v3, v4
 brif v5, block1, block2
block1:
 return v0
block2:
 return v1
}";
#[test]
fn extended_integer_conditions_branch_directly() {
    for target in [Target::Aarch64AppleDarwin, Target::X86_64LinuxGnu] {
        let set = if target == Target::Aarch64AppleDarwin {
            "cset"
        } else {
            "setl"
        };
        for cc in ["ne", "eq"] {
            let src = BOOLEAN.replace("icmp.ne", &format!("icmp.{cc}"));
            let baseline = output(&src, target, SelectionOptions::default());
            let selected = output(&src, target, SelectionOptions::ALL);
            let set = if target == Target::Aarch64AppleDarwin {
                "cset"
            } else {
                "setl"
            };
            // Baseline runs no cover: the compare result is materialized.
            assert!(instruction_count(&baseline, set) >= 1, "{baseline}");
            assert_eq!(instruction_count(&selected, set), 0, "{selected}");
            assert_eq!(instruction_count(&selected, "cmp"), 1, "{selected}");
        }
        // Boolean conversion is only valid for a known 0/1 producer; signed
        // narrow data, truncation, other comparisons, sharing and intervening
        // operations must preserve their original materializations.
        for src in [
            BOOLEAN.replace("uext.i32", "sext.i32"),
            BOOLEAN.replace("icmp.ne", "icmp.slt"),
            BOOLEAN.replace("iconst.i32 0", "iconst.i32 2"),
            BOOLEAN.replace("return v0", "v6 = uext.i64 v2\n return v6"),
            BOOLEAN
                .replace("v3 = uext", "v6 = iadd v0, v1\n v3 = uext")
                .replace("return v0", "return v6"),
        ] {
            let selected = output(&src, target, SelectionOptions::ALL);
            assert_eq!(instruction_count(&selected, set), 1, "{selected}");
        }
    }
}

#[test]
fn allocation_reads_base_and_compare_leaves_at_the_consumer() {
    use keel_codegen::select::{Selection, Target as SelectTarget};
    for target in [SelectTarget::Aarch64, SelectTarget::X86] {
        for src in [source("i64", 8, "return v3"), BOOLEAN.to_owned()] {
            let module = keel_ir::parse(&src).unwrap();
            let f = &module.functions[0];
            let insts = f.block_insts(f.blocks().next().unwrap());
            let selection = Selection::compute_with_options(f, target, SelectionOptions::ALL);
            let params = f.block_params(f.blocks().next().unwrap());
            if src.contains("ptradd") {
                assert!(selection.covered(insts[1]));
                assert_eq!(selection.operands(f, insts[2]), vec![params[0]]);
            } else {
                assert!(selection.covered(insts[0]));
                assert!(selection.covered(insts[1]));
                assert_eq!(selection.operands(f, insts[3]), params);
            }
        }
    }
}
#[test]
fn atomics_stay_base_only_and_volatile_accesses_stay_in_place() {
    for target in [Target::Aarch64AppleDarwin, Target::X86_64LinuxGnu] {
        let src = source("i64", 8, "return v3");
        let atomic = src.replace("load.i64", "atomic_load.i64 acquire");
        let selected = output(&atomic, target, SelectionOptions::ALL);
        assert_eq!(instruction_count(&selected, "add"), 1, "{selected}");
        let volatile = src.replace("load.i64", "load.i64 volatile align 8");
        let selected = output(&volatile, target, SelectionOptions::ALL);
        assert_eq!(instruction_count(&selected, "add"), 0, "{selected}");
        let loads = if target == Target::Aarch64AppleDarwin {
            "ldr"
        } else {
            "mov"
        };
        assert!(instruction_count(&selected, loads) > 0, "{selected}");
    }
}
#[test]
fn calls_and_other_flag_producers_prevent_condition_covers() {
    for target in [Target::Aarch64AppleDarwin, Target::X86_64LinuxGnu] {
        let set = if target == Target::Aarch64AppleDarwin {
            "cset"
        } else {
            "setl"
        };
        for src in [
            format!(
                "decl @clobber()\n{}",
                BOOLEAN.replace("v3 = uext", "call @clobber()\n v3 = uext")
            ),
            BOOLEAN.replace("v3 = uext", "v6 = icmp.eq v0, v1\n v3 = uext"),
            BOOLEAN.replace("v3 = uext", "jump block3\nblock3:\n v3 = uext"),
        ] {
            let selected = output(&src, target, SelectionOptions::ALL);
            assert!(instruction_count(&selected, set) > 0, "{selected}");
        }
    }
}

#[test]
fn shared_zero_operand_and_materialized_outer_condition_keep_exact_folds() {
    let src = "func @f(i32) -> i32 {
block0(v0: i32):
 v1 = iconst.i32 0
 v2 = icmp.eq v0, v1
 v3 = uext.i32 v2
 v4 = icmp.eq v3, v1
 v5 = uext.i32 v4
 return v5
}";
    for target in [Target::Aarch64AppleDarwin, Target::X86_64LinuxGnu] {
        let selected = output(src, target, SelectionOptions::ALL);
        assert_eq!(instruction_count(&selected, "cmp"), 1, "{selected}");
        let set = if target == Target::Aarch64AppleDarwin {
            "cset"
        } else {
            "setne"
        };
        assert_eq!(instruction_count(&selected, set), 1, "{selected}");
    }
}
#[test]
fn resolved_aliases_publish_the_same_base_operand() {
    use keel_codegen::select::{Selection, Target as SelectTarget};
    let module = keel_ir::parse(
        "func @f(ptr, ptr) -> i64 {
block0(v0: ptr, v1: ptr):
 v2 = iconst.i64 8
 v3 = ptradd v1, v2
 v4 = load.i64 v3
 return v4
}",
    )
    .unwrap();
    let mut f = module.functions[0].clone();
    let block = f.blocks().next().unwrap();
    let params = f.block_params(block).to_vec();
    f.replace_all_uses(params[1], params[0]);
    let insts = f.block_insts(block);
    for target in [SelectTarget::Aarch64, SelectTarget::X86] {
        let selection = Selection::compute_with_options(&f, target, SelectionOptions::ALL);
        assert_eq!(selection.operands(&f, insts[2]), vec![params[0]]);
    }
}

#[test]
fn aarch64_pointer_stack_slots_fold_their_offset() {
    let src = "decl @use(ptr)
func @f(ptr) -> ptr {
    ss0 = stack_slot 8, align 8
    ss1 = stack_slot 8, align 8
block0(v0: ptr):
    v1 = stack_addr ss0
    v2 = stack_addr ss1
    store v0, v1
    store v0, v2
    call @use(v1)
    v3 = load.ptr v1
    v4 = load.ptr v2
    v5 = ptrtoint.i64 v3
    v6 = ptrtoint.i64 v4
    v7 = iadd v5, v6
    v8 = inttoptr.ptr v7
    return v8
}";
    let asm = output(src, Target::Aarch64AppleDarwin, SelectionOptions::default());
    // The frame pointer, the call's argument, the sum and the frame release.
    assert_eq!(instruction_count(&asm, "add"), 4, "{asm}");
    assert!(asm.contains("\tadd\tx29, sp, #32\n"), "{asm}");
    assert!(asm.contains("\tadd\tsp, sp, #48\n"), "{asm}");
    assert!(asm.contains("\tstr\tx9, [sp, #8]\n"), "{asm}");
    assert!(asm.contains("\tldr\tx10, [sp, #8]\n"), "{asm}");
}
#[test]
fn gcm_copies_of_a_shared_field_address_fold_into_each_access() {
    // One field address from an incoming pointer serves a load and a store
    // in two blocks of a loop. Selection folds it there only on AArch64. On
    // x86 it needs its own register, until GCM gives the store a copy.
    let src = "func @f(ptr, i64) -> i64 {
block0(v0: ptr, v1: i64):
 v2 = iconst.i64 24
 v3 = ptradd v0, v2
 v4 = iconst.i64 0
 jump block1(v4)
block1(v5: i64):
 v6 = load.i64 v3
 v7 = icmp.ult v5, v6
 brif v7, block2, block3
block2:
 v8 = iadd v5, v1
 store v8, v3
 jump block1(v8)
block3:
 return v5
}";
    for target in [Target::Aarch64AppleDarwin, Target::X86_64LinuxGnu] {
        let mut module = keel_ir::parse(src).unwrap();
        keel_ir::verify_module(&module).unwrap();
        let shared = compile_with_options(&module, target, SelectionOptions::ALL).unwrap();
        keel_opt::run_passes(&mut module, &["gcm"]).unwrap();
        let split = compile_with_options(&module, target, SelectionOptions::ALL).unwrap();
        assert_eq!(
            instruction_count(&split, "add"),
            instruction_count(&shared, "add") - usize::from(target == Target::X86_64LinuxGnu),
            "{split}"
        );
        let folded = if target == Target::Aarch64AppleDarwin {
            ", #24]"
        } else {
            " + 24]"
        };
        assert_eq!(split.matches(folded).count(), 2, "{split}");
    }
}

#[test]
fn adjacent_proven_float_loads_pair_without_widening_the_footprint() {
    for (ty, bytes) in [("f32", 4), ("f64", 8)] {
        for (flags, pair) in [
            ("trap_ub", true),
            ("notrap", true),
            ("", false),
            ("volatile", false),
        ] {
            let src = format!(
                "func @f(ptr) -> {ty} {{\nblock0(v0:ptr):\n v1=iconst.i64 {bytes}\n v2=ptradd v0,v1\n v3=load.{ty} {flags} v0\n v4=load.{ty} {flags} v2\n v5=fadd v3,v4\n return v5\n}}"
            );
            let asm = output(&src, Target::Aarch64AppleDarwin, SelectionOptions::ALL);
            let class = if ty == "f32" { "s" } else { "d" };
            assert_eq!(asm.contains(&format!("ldp\t{class}")), pair, "{asm}");
            let spaced = src.replace(
                &format!("iconst.i64 {bytes}"),
                &format!("iconst.i64 {}", bytes * 2),
            );
            assert!(
                !output(&spaced, Target::Aarch64AppleDarwin, SelectionOptions::ALL)
                    .contains(&format!("ldp\t{class}"))
            );
        }
    }
}
