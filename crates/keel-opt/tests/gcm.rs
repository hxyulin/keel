mod support;
use keel_ir::{BinaryOp, Function, InsertPoint, InstData, Signature, Type};
use support::execute;

#[test]
fn high_fanout_and_repeated_operands_keep_the_same_schedule() {
    let mut func = Function::new("fanout", Signature::new(&[Type::I64], &[Type::I64]));
    let entry = func.create_block();
    let input = func.append_block_param(entry, Type::I64);
    let one = func.ins(InsertPoint::End(entry)).iconst(Type::I64, 1);
    let mut sum = input;
    for _ in 0..1024 {
        let twice = func.ins(InsertPoint::End(entry)).iadd(one, one);
        sum = func.ins(InsertPoint::End(entry)).iadd(sum, twice);
    }
    // Keep the scheduler active even when straight-line functions skip it.
    let exit = func.create_block();
    let result = func.append_block_param(exit, Type::I64);
    func.ins(InsertPoint::End(entry)).jump(exit, &[sum]);
    func.ins(InsertPoint::End(exit)).return_(&[result]);
    let before = func.to_string();
    assert!(
        !keel_opt::find_pass("gcm")
            .unwrap()
            .run(&mut func, &Default::default())
    );
    keel_ir::verify(&func).unwrap();
    assert_eq!(before, func.to_string());
    for input in [0, 1, u64::MAX] {
        assert_eq!(execute(&func, &[input]), input.wrapping_add(2048));
    }
}

#[test]
fn one_block_can_still_split_an_address_between_foldable_loads() {
    let mut module = keel_ir::parse(
        "func @f(ptr) -> i64 {
        block0(v0: ptr):
            v1 = iconst.i64 8
            v2 = ptradd v0, v1
            v3 = load.i64 v2
            v4 = load.i64 v2
            v5 = iadd v3, v4
            return v5
        }",
    )
    .unwrap();
    keel_opt::run_passes(&mut module, &["gcm"]).unwrap();
    keel_ir::verify_module(&module).unwrap();
    assert_eq!(module.to_string().matches("ptradd").count(), 2);
}

#[test]
fn shared_constants_preserve_each_blocks_first_use() {
    let source = "func @f(i64, i8) -> i64 {
block0(v0: i64, v1: i8):
    v2 = iconst.i64 7
    v7 = iconst.i64 11
    brif v1, block1, block2
block1:
    v3 = iadd v2, v7
    v8 = iadd v0, v3
    return v8
block2:
    v4 = imul v2, v7
    v9 = iadd v0, v4
    return v9
}";
    let original = keel_ir::parse(source).unwrap();
    let mut module = original.clone();
    keel_opt::run_passes(&mut module, &["gcm"]).unwrap();
    assert_eq!(
        module.functions[0]
            .layout_insts()
            .filter(|(_, i)| matches!(
                module.functions[0].inst_data(*i),
                keel_ir::InstData::Iconst { .. }
            ))
            .count(),
        4
    );
    for x in [0, 1, 17, u64::MAX] {
        for condition in [0, 1] {
            assert_eq!(
                execute(&module.functions[0], &[x, condition]),
                execute(&original.functions[0], &[x, condition])
            );
        }
    }
    assert!(
        !keel_opt::find_pass("gcm")
            .unwrap()
            .run(&mut module.functions[0], &Default::default())
    );
}

#[test]
fn x86_size_places_the_reused_load_on_the_outer_wrapping_add() {
    let source = r#"
func @f(i32, i32, i32) -> i32 {
    ss0 = stack_slot 4, align 4
block0(v0:i32, v1:i32, v2:i32):
    v3 = stack_addr ss0
    store v0, v3
    v4 = load.i32 v3
    jump block1
block1:
    v5 = iconst.i32 1
    v6 = iadd v1, v5
    v7 = xor v2, v5
    v8 = iadd v6, v4
    v9 = iadd v8, v7
    v10 = xor v4, v9
    v11 = iadd v10, v4
    v12 = xor v11, v4
    return v12
}
"#;
    let original = keel_ir::parse(source).unwrap();
    let mut m = original.clone();
    keel_opt::run_passes_for_target(&mut m, &["x86-size-local"], keel_opt::VectorTarget::X86Sse2)
        .unwrap();
    keel_ir::verify_module(&m).unwrap();
    let f = &m.functions[0];
    assert!(f.to_string().contains("v9 = iadd v8, v4"), "{f}");
    for args in [[0, 1, 2], [u32::MAX as u64, (1 << 31) - 1, 124]] {
        assert_eq!(execute(f, &args), execute(&original.functions[0], &args));
    }
}

#[test]
fn x86_extracts_scaled_fields_in_i32_when_they_fit() {
    let mut source = String::new();
    for (name, start, mask, scale) in [
        ("right", 7, 255, 4),
        ("left", 3, 255, 4),
        ("same", 4, 255, 4),
        // The combined mask sets the sign bit of the i32 constant.
        ("high", 4, -1, 4),
        ("wide", 3, -1, 4),
        ("lea", 7, 255, 3),
    ] {
        source.push_str(&format!(
            "func @{name}(i32) -> i64 {{
block0(v0: i32):
    v1 = iconst.i32 {start}
    v2 = ushr v0, v1
    v3 = iconst.i32 {mask}
    v4 = and v2, v3
    v5 = sext.i64 v4
    v6 = iconst.i64 {scale}
    v7 = shl v5, v6
    return v7
}}
"
        ));
    }
    let original = keel_ir::parse(&source).unwrap();
    for passes in [&["x86-size-local"][..], keel_opt::DEFAULT_PIPELINE] {
        let mut m = original.clone();
        keel_opt::run_passes_for_target(&mut m, passes, keel_opt::VectorTarget::X86Sse2).unwrap();
        keel_ir::verify_module(&m).unwrap();
        for (i, f) in m.functions.iter().enumerate() {
            let wide_shift = f.layout_insts().any(|(_, inst)| {
                matches!(
                    f.inst_data(inst),
                    InstData::Binary {
                        op: BinaryOp::Shl,
                        ..
                    }
                ) && f.value_type(f.first_result(inst)) == Type::I64
            });
            assert_eq!(wide_shift, i >= 4, "{f}");
            for x in [0, 0x1357_9bdf, 0x8000_0000, 0xffff_ffff] {
                assert_eq!(execute(f, &[x]), execute(&original.functions[i], &[x]));
            }
        }
    }
}

#[test]
fn x86_scaled_field_preserves_the_zero_guard() {
    let source = "func @guarded(i32) -> i64 {
entry(v0: i32):
    v1 = iconst.i32 16
    v2 = ushr v0, v1
    v3 = iconst.i32 255
    v4 = and v2, v3
    brif v4, scale, empty
scale:
    v5 = uext.i64 v4
    v6 = iconst.i64 4
    v7 = shl v5, v6
    return v7
empty:
    v8 = iconst.i64 -1
    return v8
}";
    for (src, folded) in [
        (source.to_owned(), true),
        // The high field bit would disappear from a 32-bit zero test.
        (source.replace("iconst.i64 4", "iconst.i64 25"), false),
        // A second use that observes the numeric field must stay unscaled.
        (
            source.replace(
                "brif v4, scale, empty",
                "v9 = iconst.i32 1\n    v10 = icmp.eq v4, v9\n    brif v10, scale, empty",
            ),
            false,
        ),
    ] {
        let original = keel_ir::parse(&src).unwrap();
        let mut m = original.clone();
        keel_opt::run_passes_for_target(
            &mut m,
            &["x86-size-local"],
            keel_opt::VectorTarget::X86Sse2,
        )
        .unwrap();
        keel_ir::verify_module(&m).unwrap();
        let f = &m.functions[0];
        let has_shift = f.layout_insts().any(|(_, i)| {
            matches!(
                f.inst_data(i),
                InstData::Binary {
                    op: BinaryOp::Shl,
                    ..
                }
            )
        });
        assert_eq!(!has_shift, folded, "{f}");
        for x in [0, 0x10000, 0x800000, 0xff000000, 0xffff_ffff] {
            assert_eq!(execute(f, &[x]), execute(&original.functions[0], &[x]));
        }
    }
}

#[test]
fn x86_zero_extends_differences_only_under_an_unsigned_upper_bound() {
    let source = "func @digit(i32) -> i64 {
entry(v0: i32):
    v1 = iconst.i32 48
    v2 = isub v0, v1
    v3 = sext.i64 v2
    v4 = iconst.i64 9
    v5 = icmp.ugt v3, v4
    brif v5, outside, inside
inside:
    return v3
outside:
    v6 = iconst.i64 -1
    return v6
}";
    for (ir, fold) in [
        (source.to_owned(), true),
        (
            source
                .replace("ugt", "ule")
                .replace("outside, inside", "inside, outside"),
            true,
        ),
        (source.replace("ugt", "sgt"), false),
        (source.replace("i64 9", "i64 2147483648"), false),
        (source.replace("outside, inside", "inside, outside"), false),
        (source.replace("return v6", "jump inside"), false),
        (source.replace("return v6", "return v3"), false),
    ] {
        let original = keel_ir::parse(&ir).unwrap();
        let mut m = original.clone();
        keel_opt::run_passes_for_target(
            &mut m,
            &["x86-size-local"],
            keel_opt::VectorTarget::X86Sse2,
        )
        .unwrap();
        keel_ir::verify_module(&m).unwrap();
        let f = &m.functions[0];
        assert_eq!(f.to_string().contains("uext.i64"), fold, "{f}");
        for x in [0, 47, 48, 57, 58, 0x8000_002f, 0x8000_0030, 0xffff_ffff] {
            assert_eq!(
                execute(f, &[x]),
                execute(&original.functions[0], &[x]),
                "{ir}"
            );
        }
    }
}

#[test]
fn rematerialized_branch_arguments_preserve_comparisons_and_locations() {
    use keel_ir::{InstData, ValueDef};
    let mut module = keel_ir::parse(include_str!("golden/srclocs.keel")).unwrap();
    for _ in 0..2 {
        keel_opt::run_passes(&mut module, &["gcm-size", "const-fold"]).unwrap();
        keel_ir::verify_module(&module).unwrap();
        for name in ["branch_arguments", "float_branch_arguments"] {
            let f = module.functions.iter().find(|f| f.name == name).unwrap();
            for block in f.blocks() {
                let insts = f.block_insts(block);
                let branch = *insts.last().unwrap();
                let InstData::Brif { cond, .. } = *f.inst_data(branch) else {
                    continue;
                };
                let ValueDef::Result(compare, _) = f.value_def(f.resolve(cond)) else {
                    continue;
                };
                assert_eq!(insts[insts.len() - 2], compare, "{f}");
                assert_eq!(
                    f.inst_loc(compare).unwrap().line,
                    f.inst_loc(branch).unwrap().line
                );
            }
            for (_, i) in f.layout_insts() {
                if let InstData::Iconst { imm, .. } = f.inst_data(i) {
                    let expected = if name == "branch_arguments" { 10 } else { 20 };
                    assert_eq!(
                        f.inst_loc(i).unwrap().line,
                        expected + u32::from(*imm == 99)
                    );
                }
            }
        }
        let f = module
            .functions
            .iter()
            .find(|f| f.name == "branch_arguments")
            .unwrap();
        for a in [0, 1, u64::MAX] {
            for b in [0, 1, u64::MAX] {
                for gate in [0, 1, 255] {
                    let expected = if gate == 0 {
                        0
                    } else if a < b {
                        99
                    } else {
                        a
                    };
                    assert_eq!(execute(f, &[a, b, gate]), expected);
                }
            }
        }
        let f = module
            .functions
            .iter()
            .find(|f| f.name == "float_branch_arguments")
            .unwrap();
        for a in [f64::NEG_INFINITY, -0.0, 1.0, f64::INFINITY, f64::NAN] {
            for b in [f64::NEG_INFINITY, 0.0, 1.0, f64::INFINITY, f64::NAN] {
                let args = [keel_ir_interp::Val::f64(a), keel_ir_interp::Val::f64(b)];
                let result = keel_ir_interp::Interpreter::for_function(f).call(&f.name, &args);
                assert_eq!(support::first_result(result, f), if a < b { 0 } else { 99 });
            }
        }
    }
}

#[test]
fn shared_users_of_both_overflow_results_are_scheduled_once() {
    let source = "func @f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 0
    jump block1(v2)
block1(v3: i64):
    v4, v5 = sadd_overflow v0, v0
    v6 = select v5, v4, v0
    v7 = iconst.i64 1
    v8 = iadd v3, v7
    v9 = icmp.ult v8, v1
    brif v9, block1(v8), block2(v6)
block2(v10: i64):
    return v10
}";
    let original = keel_ir::parse(source).unwrap();
    keel_ir::verify_module(&original).unwrap();
    let schedules = (0..32).map(|subset| {
        let other = ["const-fold", "phi-simplify", "simplify-cfg", "gvn", "dce"];
        let mut names = vec!["gcm"];
        names.extend(
            other
                .iter()
                .enumerate()
                .filter(|(i, _)| subset & (1 << i) != 0)
                .map(|(_, &name)| name),
        );
        names
    });
    // The Size schedule numbers values between two motion passes. Exercise
    // both results and the loop-carried value through that composition too.
    for names in schedules.chain(std::iter::once(keel_opt::SIZE_PIPELINE.to_vec())) {
        let mut module = original.clone();
        keel_opt::run_passes(&mut module, &names).unwrap();
        keel_opt::run_passes(&mut module, &names).unwrap();
        for x in [0, 1, 1 << 62, 1 << 63, u64::MAX] {
            for n in 0..4 {
                assert_eq!(
                    execute(&module.functions[0], &[x, n]),
                    execute(&original.functions[0], &[x, n]),
                    "passes {names:?}, input {x}, {n}"
                );
            }
        }
    }
}

#[test]
fn late_placement_and_loop_exit_follow_the_dominator_tree() {
    // The first product has users in both arms, so it stays at their common
    // dominator. The sum's second user is dominated by its first, so the sum
    // sinks into block1. The product in block5 is invariant in the loop.
    let source = "func @f(i64, i8, i64) -> i64 {
block0(v0: i64, v1: i8, v20: i64):
    v2 = imul v0, v0
    v3 = iadd v0, v0
    brif v1, block1, block2
block1:
    v4 = iadd v2, v3
    jump block3(v4)
block2:
    v5 = isub v2, v0
    return v5
block3(v6: i64):
    v7 = iadd v6, v3
    v9 = iconst.i64 0
    jump block4(v9, v7)
block4(v10: i64, v11: i64):
    v12 = icmp.ult v10, v20
    brif v12, block5, block6
block5:
    v8 = imul v0, v20
    v13 = iadd v11, v8
    v14 = iconst.i64 1
    v15 = iadd v10, v14
    jump block4(v15, v13)
block6:
    return v11
}
";
    let mut module = keel_ir::parse(source).unwrap();
    let func = &mut module.functions[0];
    assert!(
        keel_opt::find_pass("gcm")
            .unwrap()
            .run(func, &Default::default())
    );
    keel_ir::verify(func).unwrap();
    // The invariant product goes to block3, the latest block outside the loop.
    let expected = "func @f(i64, i8, i64) -> i64 cc(c) {
block0(v0: i64, v1: i8, v2: i64):
    v3 = imul v0, v0
    brif v1, block1, block2
block1:
    v4 = iadd v0, v0
    v5 = iadd v3, v4
    jump block3(v5)
block2:
    v6 = isub v3, v0
    return v6
block3(v7: i64):
    v8 = iadd v7, v4
    v9 = iconst.i64 0
    v13 = imul v0, v2
    jump block4(v9, v8)
block4(v10: i64, v11: i64):
    v12 = icmp.ult v10, v2
    brif v12, block5, block6
block5:
    v14 = iadd v11, v13
    v15 = iconst.i64 1
    v16 = iadd v10, v15
    jump block4(v16, v14)
block6:
    return v11
}
";
    assert_eq!(func.to_string(), expected);

    for target in [
        keel_opt::VectorTarget::Aarch64Neon,
        keel_opt::VectorTarget::X86Sse2,
    ] {
        let mut module = keel_ir::parse(source).unwrap();
        keel_opt::run_passes_for_target(&mut module, &["gcm-size"], target).unwrap();
        keel_ir::verify_module(&module).unwrap();
        let f = &module.functions[0];
        let blocks_of_products: Vec<_> = f
            .layout_insts()
            .filter_map(|(block, inst)| {
                matches!(
                    f.inst_data(inst),
                    keel_ir::InstData::Binary {
                        op: keel_ir::BinaryOp::Imul,
                        ..
                    }
                )
                .then_some(block)
            })
            .collect();
        assert_eq!(
            blocks_of_products,
            [f.blocks().next().unwrap(), f.blocks().nth(5).unwrap()]
        );
        for condition in [0, 1] {
            for count in [0, 1, 5] {
                assert_eq!(
                    execute(f, &[7, condition, count]),
                    execute(func, &[7, condition, count])
                );
            }
        }
    }
}

#[test]
fn native_size_keeps_one_symbol_address_for_both_successors() {
    let source = r#"
data @object = align 8 { zero 8 }
func @f(i8) -> i64 {
block0(v0: i8):
    v1 = symbol_addr @object
    brif v0, block1, block2
block1:
    v2 = load.i64 v1
    return v2
block2:
    v3 = load.i32 v1
    v4 = uext.i64 v3
    return v4
}
"#;
    for target in [
        keel_opt::VectorTarget::Aarch64Neon,
        keel_opt::VectorTarget::X86Sse2,
    ] {
        let mut module = keel_ir::parse(source).unwrap();
        keel_opt::run_passes_for_target(&mut module, &["gcm-size"], target).unwrap();
        keel_ir::verify_module(&module).unwrap();
        let f = &module.functions[0];
        let blocks: Vec<_> = f
            .layout_insts()
            .filter_map(|(block, inst)| {
                matches!(f.inst_data(inst), keel_ir::InstData::SymbolAddr { .. }).then_some(block)
            })
            .collect();
        assert_eq!(blocks, [f.blocks().next().unwrap()]);
    }
}

#[test]
fn x86_size_shares_a_literal_that_needs_movabs() {
    use keel_ir::InstData;
    use keel_opt::VectorTarget;

    for (target, literal, copies) in [
        (VectorTarget::X86Sse2, 4_294_967_296i64, 1),
        (VectorTarget::X86Sse2, 4_294_967_295i64, 2),
        (VectorTarget::Aarch64Neon, 4_294_967_296i64, 2),
    ] {
        let mut module = keel_ir::parse(&format!(
            "func @literal(i8) -> i64 {{
block0(v0:i8):
    v1 = iconst.i64 {literal}
    brif v0, block1, block2
block1:
    return v1
block2:
    return v1
}}"
        ))
        .unwrap();
        keel_opt::run_passes_for_target(&mut module, &["gcm-size"], target).unwrap();
        keel_ir::verify_module(&module).unwrap();
        let f = &module.functions[0];
        assert_eq!(
            f.layout_insts()
                .filter(|&(_, i)| matches!(f.inst_data(i), InstData::Iconst { imm, .. } if *imm == literal))
                .count(),
            copies,
            "{target:?}, literal {literal}"
        );
    }
}

#[test]
fn native_size_limits_address_copies_in_wide_dispatches() {
    use keel_ir::{BinaryOp, InstData};
    use std::fmt::Write as _;

    for (offset, target, copies) in [
        (16, keel_opt::VectorTarget::X86Sse2, 3),
        (256, keel_opt::VectorTarget::X86Sse2, 1),
        (16, keel_opt::VectorTarget::Aarch64Neon, 1),
        (256, keel_opt::VectorTarget::Portable, 3),
    ] {
        let cases = (1..=64)
            .map(|n| format!("{}: block{n}", n - 1))
            .collect::<Vec<_>>()
            .join(", ");
        let mut source = format!(
            "func @dispatch(ptr, i32) -> i64 {{
block0(v0:ptr, v1:i32):
    v2 = iconst.i64 0
    switch v1, block65, [{cases}]
block1:
    v3 = iconst.i64 {offset}
    v4 = ptradd v0, v3
    v5 = load.i64 v4
    v6 = load.i64 v4
    v7 = load.i64 v4
    v8 = iadd v5, v6
    v9 = iadd v8, v7
    return v9\n"
        );
        for n in 2..=65 {
            writeln!(source, "block{n}:\n    return v2").unwrap();
        }
        source.push_str("}\n");
        let mut module = keel_ir::parse(&source).unwrap();
        keel_opt::run_passes_for_target(&mut module, &["gcm-size"], target).unwrap();
        keel_ir::verify_module(&module).unwrap();
        let f = &module.functions[0];
        assert_eq!(
            f.layout_insts()
                .filter(|&(_, inst)| matches!(
                    f.inst_data(inst),
                    InstData::Binary {
                        op: BinaryOp::Ptradd,
                        ..
                    }
                ))
                .count(),
            copies,
            "{target:?}, offset {offset}"
        );
    }
}

#[test]
fn speed_gcm_keeps_existing_addresses_in_large_stack_frames() {
    for (count, pass, expected) in [(511, "gcm", 2), (512, "gcm", 1), (512, "gcm-size", 2)] {
        let slots = (0..count)
            .map(|index| format!("    ss{index} = stack_slot 8, align 8\n"))
            .collect::<String>();
        let source = format!(
            "func @f(i8,i64) -> i64 {{
{slots}entry(v0:i8,v1:i64):
    v2 = stack_addr ss0
    brif v0,left,right
left:
    store v1,v2
    v3 = load.i64 v2
    return v3
right:
    v4 = load.i64 v2
    return v4
}}"
        );
        let mut module = keel_ir::parse(&source).unwrap();
        keel_ir::verify_module(&module).unwrap();
        keel_opt::run_passes(&mut module, &[pass]).unwrap();
        keel_ir::verify_module(&module).unwrap();
        assert_eq!(
            module.to_string().matches("stack_addr ss0").count(),
            expected
        );
    }
}

/// An invoke's result exists only on its normal edge. Here that edge enters a
/// loop directly, so the result's user has no legal place outside the loop.
#[test]
fn users_of_an_invoke_result_stay_after_its_normal_edge() {
    let mut m = keel_ir::parse(
        "decl @f() -> i64
decl @g(i64) -> i64
decl @personality()
func @h() -> i64 personality @personality {
block0:
 v0 = invoke @f(), block1, block2
block1:
 v1 = iconst.i64 1
 v2 = iadd v0, v1
 v3 = call @g(v2)
 brif v3, block1, block3
block2:
 v4, v5 = landingpad cleanup
 trap
block3:
 return v3
}",
    )
    .unwrap();
    keel_ir::verify_module(&m).unwrap();
    keel_opt::run_passes(&mut m, &["gcm"]).unwrap();
    keel_ir::verify_module(&m).unwrap();
}

#[test]
fn thread_local_addresses_leave_loops_after_code_motion() {
    // The same loop for a thread-local and an ordinary counter.
    let function = |name: &str| {
        format!(
            "func @f_{name}(i64) {{
block0(v0: i64):
    v1 = iconst.i64 0
    jump block1(v1)
block1(v2: i64):
    v3 = icmp.slt v2, v0
    brif v3, block2, block3
block2:
    v4 = symbol_addr @{name}
    v5 = load.i64 v4
    v6 = iadd v5, v2
    store v6, v4
    v7 = symbol_addr @{name}
    store v2, v7
    v8 = iconst.i64 1
    v9 = iadd v2, v8
    jump block1(v9)
block3:
    return
}}
"
        )
    };
    let mut module = keel_ir::parse(&format!(
        "data @tls = thread_local align 8 {{ i64 0 }}
data @plain = align 8 {{ i64 0 }}
{}{}",
        function("tls"),
        function("plain")
    ))
    .unwrap();
    keel_ir::verify_module(&module).unwrap();
    keel_opt::run_passes(&mut module, &["gcm", "loop-addresses"]).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let addresses = |f: &Function| {
        let blocks: Vec<_> = f.blocks().collect();
        f.layout_insts()
            .filter(|&(_, i)| matches!(f.inst_data(i), keel_ir::InstData::SymbolAddr { .. }))
            .map(|(b, _)| blocks.iter().position(|&other| other == b).unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(addresses(&module.functions[0]), [0]);
    assert_eq!(addresses(&module.functions[1]), [2, 2]);
}

#[test]
fn x86_reuses_external_indexed_bases_in_call_free_loops() {
    let body = |name: &str, call: &str| {
        format!(
            "func @{name}(i64) -> i8 {{
entry(v0: i64):
    jump head(v0)
head(v1: i64):
    v2 = symbol_addr @table
    v3 = ptradd v2, v1
    v4 = load.i8 v3
    v5 = symbol_addr @cell
    v6 = load.i8 v5
    brif v4, next, done(v6)
next:
    {call}
    v7 = iconst.i64 1
    v8 = isub v1, v7
    v9 = symbol_addr @table
    v10 = ptradd v9, v8
    v11 = load.i8 v10
    v12 = symbol_addr @cell
    v13 = load.i8 v12
    brif v11, head(v8), done(v13)
done(v14: i8):
    return v14
}}
"
        )
    };
    let original = keel_ir::parse(&format!(
        "decl data @table\ndecl data @cell\ndecl @observe()\n{}{}",
        body("leaf", ""),
        body("with_call", "call @observe()")
    ))
    .unwrap();
    for (target, hoisted) in [
        (keel_opt::VectorTarget::X86Sse2, true),
        (keel_opt::VectorTarget::Aarch64Neon, false),
    ] {
        let mut module = original.clone();
        keel_opt::run_passes_for_target(&mut module, &["loop-addresses"], target).unwrap();
        keel_ir::verify_module(&module).unwrap();
        for (index, f) in module.functions.iter().enumerate() {
            let blocks: Vec<_> = f.blocks().collect();
            let address_blocks = |name| {
                f.layout_insts()
                    .filter_map(|(block, inst)| match *f.inst_data(inst) {
                        InstData::SymbolAddr { symbol } if f.symbol_name(symbol) == name => {
                            blocks.iter().position(|&b| b == block)
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            };
            let expected: &[usize] = if index == 0 && hoisted { &[0] } else { &[1, 2] };
            assert_eq!(address_blocks("table"), expected);
            assert_eq!(address_blocks("cell"), [1, 2]);
        }
    }
}

#[test]
fn balanced_motion_hoists_from_short_loops_and_keeps_costly_constants() {
    let function = |padding: usize| {
        let mut last = "v7".to_string();
        let mut body = String::new();
        for i in 0..padding {
            let next = format!("v{}", 100 + i);
            body += &format!("    {next} = xor {last}, v2\n");
            last = next;
        }
        format!(
            "func @f(i64, i64) -> i64 {{
block0(v0: i64, v1: i64):
    v20 = iconst.i64 1099511628211
    v21 = iconst.i64 1
    v22 = iconst.i64 0
    jump block1(v22, v1)
block1(v2: i64, v3: i64):
    v4 = icmp.slt v2, v0
    brif v4, block2, block3
block2:
    v5 = smulhi v0, v1
    v6 = imul v3, v20
    v7 = xor v6, v5
{body}    v8 = iadd v2, v21
    jump block1(v8, {last})
block3:
    return v3
}}"
        )
    };
    for (padding, hoisted) in [(0, true), (80, false)] {
        let original = keel_ir::parse(&function(padding)).unwrap();
        let mut module = original.clone();
        keel_opt::run_passes(&mut module, &["gcm-balanced"]).unwrap();
        keel_ir::verify_module(&module).unwrap();
        let f = &module.functions[0];
        let blocks: Vec<_> = f.blocks().collect();
        let block_of = |wanted: &dyn Fn(&keel_ir::InstData) -> bool| {
            let mut found = f.layout_insts().filter(|&(_, i)| wanted(f.inst_data(i)));
            let (block, _) = found.next().unwrap();
            assert!(found.next().is_none());
            blocks.iter().position(|&b| b == block).unwrap()
        };
        let invariant = block_of(&|d| {
            matches!(
                d,
                keel_ir::InstData::Binary {
                    op: keel_ir::BinaryOp::Smulhi,
                    ..
                }
            )
        });
        assert_eq!(invariant == 0, hoisted);
        let iconst =
            |n| block_of(&move |d| matches!(d, keel_ir::InstData::Iconst { imm, .. } if *imm == n));
        assert_eq!(iconst(1099511628211), 0);
        assert_eq!(iconst(1), 2);
        for n in [0, 1, 5] {
            assert_eq!(
                execute(f, &[n, 77]),
                execute(&original.functions[0], &[n, 77])
            );
        }
    }
}

#[test]
fn long_loops_keep_the_invariants_of_conditional_blocks() {
    // Every iteration runs block1, which uses v5. Only some run block2, which
    // uses v6.
    let function = |padding: usize| {
        let mut last = "v3".to_string();
        let mut body = String::new();
        for i in 0..padding {
            let next = format!("v{}", 100 + i);
            body += &format!("    {next} = xor {last}, v2\n");
            last = next;
        }
        format!(
            "func @f(i64, i64) -> i64 {{
block0(v0: i64, v1: i64):
    v20 = iconst.i64 0
    jump block1(v0, v1)
block1(v2: i64, v3: i64):
    v5 = smulhi v0, v1
{body}    v7 = xor {last}, v5
    v21 = iconst.i64 1
    v8 = isub v2, v21
    v9 = and v2, v21
    brif v9, block2, block3(v7)
block2:
    v6 = imul v0, v1
    v10 = xor v7, v6
    jump block3(v10)
block3(v11: i64):
    v12 = icmp.sgt v8, v20
    brif v12, block1(v8, v11), block4
block4:
    return v11
}}"
        )
    };
    for (padding, handler) in [(0, 0), (80, 2)] {
        let original = keel_ir::parse(&function(padding)).unwrap();
        let mut module = original.clone();
        keel_opt::run_passes(&mut module, &["gcm"]).unwrap();
        keel_ir::verify_module(&module).unwrap();
        let f = &module.functions[0];
        let block_of = |wanted: keel_ir::BinaryOp| {
            f.layout_insts()
                .find(|&(_, i)| {
                    matches!(f.inst_data(i), keel_ir::InstData::Binary { op, .. } if *op == wanted)
                })
                .and_then(|(block, _)| f.blocks().position(|b| b == block))
        };
        assert_eq!(block_of(keel_ir::BinaryOp::Smulhi), Some(0));
        assert_eq!(block_of(keel_ir::BinaryOp::Imul), Some(handler));
        for n in [1, 2, 5] {
            assert_eq!(
                execute(f, &[n, 77]),
                execute(&original.functions[0], &[n, 77])
            );
        }
    }
}

#[test]
fn balanced_motion_does_not_sink_past_branches() {
    // The loop's exit test skips v5, the branch after the loop skips v10, and
    // only one path after the loop uses v6.
    let source = "func @f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 0
    jump block1(v2, v1)
block1(v3: i64, v4: i64):
    v5 = xor v4, v0
    v6 = smulhi v4, v1
    v7 = icmp.slt v3, v0
    brif v7, block2, block3
block2:
    v8 = iconst.i64 1
    v9 = iadd v3, v8
    jump block1(v9, v5)
block3:
    v10 = imul v3, v1
    v11 = icmp.slt v3, v1
    brif v11, block4, block5
block4:
    return v10
block5:
    return v6
}";
    let placement = |pass: &str| {
        let mut module = keel_ir::parse(source).unwrap();
        keel_opt::run_passes(&mut module, &[pass]).unwrap();
        keel_ir::verify_module(&module).unwrap();
        let f = &module.functions[0];
        let blocks: Vec<_> = f.blocks().collect();
        [BinaryOp::Xor, BinaryOp::Smulhi, BinaryOp::Imul].map(|wanted| {
            let (block, _) = f
                .layout_insts()
                .find(|&(_, i)| matches!(f.inst_data(i), InstData::Binary { op, .. } if *op == wanted))
                .unwrap();
            blocks.iter().position(|&b| b == block).unwrap()
        })
    };
    assert_eq!(placement("gcm"), [2, 5, 4]);
    assert_eq!(placement("gcm-balanced"), [1, 5, 3]);
}
