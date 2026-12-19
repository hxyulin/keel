mod support;
use support::execute;

fn optimize(src: &str) -> keel_ir::Module {
    let mut module = keel_ir::parse(src).unwrap();
    keel_ir::verify_module(&module).unwrap();
    keel_opt::run_passes(&mut module, &["simplify-cfg"]).unwrap();
    module
}

fn equality_chain(cases: [i16; 8], reload: bool, write_after: Option<usize>) -> keel_ir::Module {
    use std::fmt::Write;
    let mut source = String::from("func @f(i16) -> i64 {\n    ss0 = stack_slot 2, align 2\n");
    source.push_str("block0(v0: i16):\n v1 = stack_addr ss0\n store v0, v1\n jump block1\n");
    for (case, key) in cases.into_iter().enumerate() {
        let block = case + 1;
        let value = 10 + case * 6;
        writeln!(source, "block{block}:").unwrap();
        let input = if reload {
            writeln!(source, " v{value} = stack_addr ss0").unwrap();
            writeln!(source, " v{} = load.i16 align 2 notrap v{value}", value + 1).unwrap();
            if write_after == Some(case) {
                writeln!(
                    source,
                    " v{} = iconst.i16 4\n store v{}, v{value}",
                    value + 5,
                    value + 5
                )
                .unwrap();
            }
            value + 1
        } else {
            0
        };
        writeln!(
            source,
            " v{} = iconst.i16 {key}\n v{} = icmp.eq v{input}, v{}\n brif v{}, block{}, block{}",
            value + 2,
            value + 3,
            value + 2,
            value + 3,
            block + 10,
            block + 1,
        )
        .unwrap();
        writeln!(
            source,
            "block{}:\n v{} = iconst.i64 {case}\n return v{}",
            block + 10,
            value + 4,
            value + 4
        )
        .unwrap();
    }
    source.push_str("block9:\n v70 = iconst.i64 -1\n return v70\n}\n");
    keel_ir::parse(&source).unwrap()
}

#[test]
fn dense_equality_chain_reuses_one_read() {
    for (reload, write_after) in [
        (false, None),
        (true, None),
        (true, Some(0)),
        (true, Some(4)),
    ] {
        let original = equality_chain([0, 1, 2, 3, 4, 5, 6, 7], reload, write_after);
        let mut optimized = original.clone();
        keel_opt::run_passes(&mut optimized, &["dense-switch"]).unwrap();
        keel_ir::verify_module(&optimized).unwrap();
        assert_eq!(
            optimized.to_string().contains("switch "),
            write_after.is_none()
        );
        for value in [0, 1, 4, 7, 8, u16::MAX as u64] {
            assert_eq!(
                execute(&optimized.functions[0], &[value]),
                execute(&original.functions[0], &[value]),
            );
        }
    }
}

#[test]
fn dense_equality_chain_uses_bit_patterns_and_keeps_the_default() {
    let original = equality_chain([-1, -8, -3, -7, -2, -6, -5, -4], false, None);
    let mut optimized = original.clone();
    keel_opt::run_passes(&mut optimized, &["dense-switch"]).unwrap();
    keel_ir::verify_module(&optimized).unwrap();
    assert!(optimized.to_string().contains("switch "));
    for value in [0, 7, 65527, 65528, 65532, 65535] {
        assert_eq!(
            execute(&optimized.functions[0], &[value]),
            execute(&original.functions[0], &[value]),
            "selector bits {value:#x}"
        );
    }
}

#[test]
fn forwarding_substitutes_permutations_and_repeated_arguments() {
    let src = "func @f(i64, i64, i8) -> i64 {
block0(v0: i64, v1: i64, v2: i8):
    brif v2, block1(v0, v1), block2(v0, v1)
block1(v3: i64, v4: i64):
    jump block3(v4, v3)
block2(v5: i64, v6: i64):
    jump block3(v5, v5)
block3(v7: i64, v8: i64):
    v9 = imul v7, v7
    v10 = iadd v9, v8
    return v10
}";
    let original = keel_ir::parse(src).unwrap();
    let optimized = optimize(src);
    assert_eq!(optimized.functions[0].blocks().count(), 1);
    for a in [0, 1, 7, u64::MAX] {
        for b in [0, 2, 9, u64::MAX] {
            for condition in [0, 1] {
                assert_eq!(
                    execute(&original.functions[0], &[a, b, condition]),
                    execute(&optimized.functions[0], &[a, b, condition])
                );
            }
        }
    }
    let mut second = optimized;
    assert!(
        !keel_opt::find_pass("simplify-cfg")
            .unwrap()
            .run(&mut second.functions[0], &Default::default())
    );
}

#[test]
fn externally_used_parameter_keeps_its_definition() {
    let src = "func @f(i64, i64, i8) -> i64 {
block0(v0: i64, v1: i64, v2: i8):
    brif v2, block1(v0), block1(v1)
block1(v3: i64):
    jump block2
block2:
    return v3
}";
    let optimized = optimize(src);
    assert_eq!(optimized.functions[0].blocks().count(), 1);
    assert_eq!(execute(&optimized.functions[0], &[40, 99, 0]), 99);
    assert_eq!(execute(&optimized.functions[0], &[40, 99, 1]), 40);
}

#[test]
fn forwarding_cycle_terminates_and_retains_nontermination() {
    let src = "func @f(i64) {
block0(v0: i64):
    jump block1(v0)
block1(v1: i64):
    jump block2(v1)
block2(v2: i64):
    jump block1(v2)
}";
    let mut module = optimize(src);
    assert_eq!(module.functions[0].blocks().count(), 2);
    assert!(
        !keel_opt::find_pass("simplify-cfg")
            .unwrap()
            .run(&mut module.functions[0], &Default::default())
    );
    assert!(module.functions[0].layout_insts().all(|(_, i)| matches!(
        module.functions[0].inst_data(i),
        keel_ir::InstData::Jump { .. }
    )));
}

#[test]
fn forwarding_preserves_parameterized_loop_backedges() {
    let src = "func @f(i64) -> i64 {
block0(v0: i64):
    v1 = iconst.i64 0
    jump block1(v1)
block1(v2: i64):
    v3 = iconst.i64 1
    v4 = iadd v2, v3
    v5 = icmp.ult v4, v0
    brif v5, block2(v4), block3(v4)
block2(v6: i64):
    jump block1(v6)
block3(v7: i64):
    return v7
}";
    let original = keel_ir::parse(src).unwrap();
    for subset in 0..32 {
        let other = ["const-fold", "phi-simplify", "gvn", "dce", "gcm"];
        let mut names = vec!["simplify-cfg"];
        names.extend(
            other
                .iter()
                .enumerate()
                .filter(|(i, _)| subset & (1 << i) != 0)
                .map(|(_, &name)| name),
        );
        let mut module = original.clone();
        keel_opt::run_passes(&mut module, &names).unwrap();
        keel_opt::run_passes(&mut module, &names).unwrap();
        for input in 0..32 {
            assert_eq!(
                execute(&module.functions[0], &[input]),
                execute(&original.functions[0], &[input]),
                "passes {names:?}, input {input}"
            );
        }
    }
}

#[test]
fn merging_long_chain_preserves_instruction_order_and_external_parameter_uses() {
    // Arithmetic prevents forwarding, so merging must consume the chain.
    // Descending control flow also differs from the block layout order.
    let mut src = String::from("func @f(i64) -> i64 {\nblock0(v0: i64):\n jump block128(v0)\n");
    for block in 1..=128 {
        let param = block * 3;
        src.push_str(&format!(
            "block{block}(v{param}: i64):\n v{} = iconst.i64 {block}\n v{} = isub v{param}, v{}\n",
            param + 1,
            param + 2,
            param + 1,
        ));
        if block == 1 {
            // v0 is defined outside every merged block.
            src.push_str(&format!(" v999 = iadd v{}, v0\n return v999\n", param + 2));
        } else {
            src.push_str(&format!(" jump block{}(v{})\n", block - 1, param + 2));
        }
    }
    src.push('}');
    let optimized = optimize(&src);
    let func = &optimized.functions[0];
    assert_eq!(func.blocks().count(), 1);
    let constants: Vec<_> = func
        .layout_insts()
        .filter_map(|(_, inst)| match func.inst_data(inst) {
            keel_ir::InstData::Iconst { imm, .. } => Some(*imm),
            _ => None,
        })
        .collect();
    assert_eq!(constants, (1..=128).rev().collect::<Vec<_>>());
    for input in [0u64, 1, 8192, u64::MAX] {
        assert_eq!(
            execute(func, &[input]),
            input.wrapping_sub(128 * 129 / 2).wrapping_add(input)
        );
    }
    assert_eq!(optimized.to_string(), optimize(&src).to_string());
    let mut again = optimized.clone();
    assert!(
        !keel_opt::find_pass("simplify-cfg")
            .unwrap()
            .run(&mut again.functions[0], &Default::default())
    );
}

#[test]
fn unreachable_predecessor_does_not_block_a_single_sweep_merge() {
    let source = "func @f(i32) -> i32 {
block0(v0: i32):
    jump block2(v0)
block1:
    v1 = iconst.i32 42
    jump block2(v1)
block2(v2: i32):
    return v2
}";
    for pass in ["fast-cfg", "simplify-cfg"] {
        let mut module = keel_ir::parse(source).unwrap();
        keel_opt::run_passes(&mut module, &[pass]).unwrap();
        keel_ir::verify_module(&module).unwrap();
        let f = &module.functions[0];
        assert_eq!(f.blocks().count(), 1);
        assert_eq!(execute(f, &[7]), 7);
    }
}

#[test]
fn merging_folds_parallel_edges_and_preserves_diamond_join() {
    let src = "func @f(i64, i64, i8) -> i64 {
block0(v0: i64, v1: i64, v2: i8):
    jump block1
block1:
    v3 = iadd v0, v1
    brif v2, block2(v3), block2(v0)
block2(v4: i64):
    v5 = isub v4, v1
    brif v2, block3(v5), block4(v5)
block3(v6: i64):
    v7 = iadd v6, v0
    jump block5(v7)
block4(v8: i64):
    v9 = isub v8, v0
    jump block5(v9)
block5(v10: i64):
    jump block6(v10)
block6(v11: i64):
    return v11
}";
    let original = keel_ir::parse(src).unwrap();
    let optimized = optimize(src);
    assert_eq!(optimized.functions[0].blocks().count(), 4);
    for a in [0, 7, u64::MAX] {
        for b in [0, 11, u64::MAX] {
            for cond in [0, 1] {
                assert_eq!(
                    execute(&original.functions[0], &[a, b, cond]),
                    execute(&optimized.functions[0], &[a, b, cond]),
                );
            }
        }
    }
}

#[test]
fn merging_switch_dispatch_preserves_duplicate_label_edges_and_layout_holes() {
    // Computed gotos lower to a switch over label numbers. Both case edges
    // to block2 must survive even when the switch moves into block0.
    let src = "func @f(i32, i64) -> i64 {
block0(v0: i32, v1: i64):
    jump block1
block99:
    trap
block1:
    switch v0, block3(v1), [1: block2(v1), 2: block2(v1)]
block2(v2: i64):
    v3 = iadd v2, v1
    jump block4(v3)
block3(v4: i64):
    v5 = isub v4, v1
    jump block4(v5)
block4(v6: i64):
    return v6
}";
    let optimized = optimize(src);
    assert_eq!(optimized.functions[0].blocks().count(), 4);
    let switch = optimized.functions[0]
        .layout_insts()
        .find_map(|(_, inst)| match optimized.functions[0].inst_data(inst) {
            keel_ir::InstData::Switch { dests, .. } => Some(dests),
            _ => None,
        })
        .unwrap();
    assert_eq!(switch.len(), 3);
    assert_eq!(switch[1].block, switch[2].block);
    assert_ne!(switch[0].block, switch[1].block);
    assert_eq!(optimized.to_string(), optimize(src).to_string());
}

#[test]
fn merging_cycle_preserves_entry_and_creates_self_loop() {
    for two_block_cycle in [false, true] {
        // Both fixtures keep entry outside the cycle. Constants prevent
        // forwarding, so the two-block case must merge into a self-loop.
        let tail = if two_block_cycle {
            "jump block2\nblock2:\n    v1 = iconst.i64 2\n    jump block1"
        } else {
            "jump block1"
        };
        let src = format!(
            "func @f() {{
block0:
    jump block1
block1:
    v0 = iconst.i64 1
    {tail}
}}"
        );
        let optimized = optimize(&src);
        let func = &optimized.functions[0];
        let entry = func.entry_block().unwrap();
        assert_eq!(func.blocks().count(), 2);
        let loop_block = func.blocks().last().unwrap();
        assert_ne!(loop_block, entry);
        let entry_term = *func.block_insts(entry).last().unwrap();
        assert_eq!(
            func.inst_data(entry_term).branch_dests()[0].block,
            loop_block
        );
        let term = *func.block_insts(loop_block).last().unwrap();
        assert_eq!(func.inst_data(term).branch_dests()[0].block, loop_block);
        let constants: Vec<_> = func
            .layout_insts()
            .filter_map(|(_, inst)| match func.inst_data(inst) {
                keel_ir::InstData::Iconst { imm, .. } => Some(*imm),
                _ => None,
            })
            .collect();
        assert_eq!(
            constants,
            if two_block_cycle { vec![1, 2] } else { vec![1] }
        );
        keel_ir::verify_module(&optimized).unwrap();
        assert_eq!(optimized.to_string(), optimize(&src).to_string());
        let mut again = optimized.clone();
        assert!(
            !keel_opt::find_pass("simplify-cfg")
                .unwrap()
                .run(&mut again.functions[0], &Default::default())
        );
    }
}

#[test]
fn merging_moves_invoke_without_changing_normal_or_unwind_edges() {
    let src = "decl @may_throw(i32) -> i32
decl @personality()
func @f(i32) -> i32 personality @personality {
block0(v0: i32):
    jump block1
block1:
    v1 = invoke @may_throw(v0), block2, block3
block2:
    jump block4(v1)
block3:
    v2, v3 = landingpad cleanup
    return v0
block4(v4: i32):
    v5 = iadd v4, v0
    return v5
}";
    let optimized = optimize(src);
    let func = &optimized.functions[0];
    assert_eq!(func.blocks().count(), 3);
    let invoke = *func
        .block_insts(func.entry_block().unwrap())
        .last()
        .unwrap();
    let keel_ir::InstData::Invoke { dests, .. } = func.inst_data(invoke) else {
        panic!("entry must retain invoke");
    };
    assert_ne!(dests[0].block, dests[1].block);
    assert!(dests.iter().all(|dest| dest.args.is_empty()));
    assert!(matches!(
        func.inst_data(func.block_insts(dests[1].block)[0]),
        keel_ir::InstData::LandingPad { .. }
    ));
    assert_eq!(optimized.to_string(), optimize(src).to_string());
}

#[test]
fn removing_the_last_pad_that_catches_a_type_retires_its_eh_typeid() {
    // block8 is behind a branch on a constant, so block4 leaves the
    // function. block5 still asks for the selector of @B.
    let source = |first_pad: &str| {
        format!(
            "decl @personality()
decl @may(i64) -> i64
decl data @A
decl data @B
func @f(i64) -> i64 personality @personality {{
block0(v0: i64):
    v1 = invoke @may(v0), block1, block3
block1:
    v20 = iconst.i8 0
    brif v20, block8, block2
block8:
    v2 = invoke @may(v1), block2, block4
block2:
    return v1
block3:
    v3, v4 = landingpad {first_pad}
    jump block5(v4)
block4:
    v5, v6 = landingpad catch @B, catch null
    jump block5(v6)
block5(v7: i32):
    v8 = eh_typeid @B
    v9 = icmp.eq v7, v8
    brif v9, block6, block7
block6:
    v10 = iconst.i64 100
    return v10
block7:
    v11 = iconst.i64 200
    return v11
}}"
        )
    };
    // No remaining pad catches @B: no selector equals its type's any more.
    let stranded = optimize(&source("catch @A, catch null"));
    keel_ir::verify_module(&stranded).unwrap();
    let ir = stranded.functions[0].to_string();
    assert_eq!(ir.matches("landingpad").count(), 1, "{ir}");
    assert!(!ir.contains("eh_typeid"), "{ir}");
    assert!(ir.contains("iconst.i32 -1"), "{ir}");
    // The other pad catches @B too, so the instruction stays.
    let caught = optimize(&source("catch @A, catch @B"));
    keel_ir::verify_module(&caught).unwrap();
    let ir = caught.functions[0].to_string();
    assert_eq!(ir.matches("landingpad").count(), 1, "{ir}");
    assert!(ir.contains("eh_typeid @B"), "{ir}");
}

#[test]
fn same_destination_arguments_become_parallel_selects_in_default_pipeline() {
    let src = "func @f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v3 = icmp.sgt v0, v1
    brif v3, block1(v0, v1), block1(v1, v0)
block1(v2: i64, v4: i64):
    v5 = isub v2, v4
    v6 = iconst.i64 7
    v7 = iadd v5, v6
    return v7
}";
    let mut module = keel_ir::parse(src).unwrap();
    keel_opt::optimize(&mut module).unwrap();
    keel_ir::verify_module(&module).unwrap();
    assert_eq!(module.functions[0].blocks().count(), 1);
    assert!(!module.functions[0].layout_insts().any(|(_, i)| matches!(
        module.functions[0].inst_data(i),
        keel_ir::InstData::Brif { .. }
    )));
    for a in [0, 1, i64::MAX as u64, i64::MIN as u64, u64::MAX] {
        for b in [0, 1, i64::MAX as u64, i64::MIN as u64, u64::MAX] {
            let (hi, lo) = if (a as i64) > (b as i64) {
                (a, b)
            } else {
                (b, a)
            };
            assert_eq!(
                execute(&module.functions[0], &[a, b]),
                hi.wrapping_sub(lo).wrapping_add(7)
            );
        }
    }
}

#[test]
fn terminal_merging_preserves_edge_permutations_and_memory_effects() {
    use keel_ir::InstData;
    let source = "func @f(i64, i64, i8) -> i64 {
ss0 = stack_slot 8, align 8
block0(v0:i64, v1:i64, v2:i8):
 v3 = stack_addr ss0
 v4 = iconst.i64 13
 store v4, v3
 brif v2, block1(v0,v1), block2(v1,v0)
block1(v5:i64,v6:i64):
 v7 = load.i64 v3
 v8 = isub v5,v6
 v9 = iadd v8,v7
 store v9,v3
 jump block3(v9)
block2(v10:i64,v11:i64):
 v12 = load.i64 v3
 v13 = isub v10,v11
 v14 = iadd v13,v12
 store v14,v3
 jump block3(v14)
block3(v15:i64):
 v16 = load.i64 v3
 v17 = iadd v15,v16
 return v17
}";
    let original = keel_ir::parse(source).unwrap();
    keel_ir::verify_module(&original).unwrap();
    let mut m = original.clone();
    keel_opt::run_passes(&mut m, &["terminal-merge"]).unwrap();
    keel_ir::verify_module(&m).unwrap();
    assert_eq!(
        m.functions[0]
            .layout_insts()
            .filter(|(_, i)| matches!(m.functions[0].inst_data(*i), InstData::Store { .. }))
            .count(),
        2
    );
    for a in [0, 1, u64::MAX] {
        for b in [0, 2, u64::MAX] {
            for gate in [0, 1] {
                let diff = if gate == 0 {
                    b.wrapping_sub(a)
                } else {
                    a.wrapping_sub(b)
                };
                let expected = diff.wrapping_add(13).wrapping_mul(2);
                assert_eq!(execute(&original.functions[0], &[a, b, gate]), expected);
                assert_eq!(execute(&m.functions[0], &[a, b, gate]), expected);
            }
        }
    }
    let once = m.to_string();
    keel_opt::run_passes(&mut m, &["terminal-merge"]).unwrap();
    assert_eq!(m.to_string(), once);
}

#[test]
fn terminal_merging_keeps_distinct_external_values_and_escaping_definitions() {
    for source in [
        "func @f(i64,i64,i8)->i64 {\nblock0(v0:i64,v1:i64,v2:i8):\n brif v2,block1,block2\nblock1:\n v3=iconst.i64 1\n v4=iadd v0,v3\n return v4\nblock2:\n v5=iconst.i64 1\n v6=iadd v1,v5\n return v6\n}",
        "func @f()->i64 {\nblock0:\n jump block1\nblock1:\n v0=iconst.i64 1\n jump block4\nblock2:\n v1=iconst.i64 1\n jump block4\nblock3:\n return v1\nblock4:\n v2=iconst.i64 0\n return v2\n}",
    ] {
        let mut m = keel_ir::parse(source).unwrap();
        keel_ir::verify_module(&m).unwrap();
        let before = m.to_string();
        keel_opt::run_passes(&mut m, &["terminal-merge"]).unwrap();
        assert_eq!(m.to_string(), before);
    }
}

#[test]
fn threads_constant_status_and_carries_the_payload_to_both_successors() {
    let source = r#"
func @f(i8, i32, i32, i32) -> i32 {
block0(v0: i8, v1: i32, v2: i32, v3: i32):
    brif v0, block1, block2
block1:
    v4 = iconst.i32 0
    jump block3(v4, v1)
block2:
    jump block3(v2, v3)
block3(v5: i32, v6: i32):
    v7 = iconst.i32 0
    v8 = icmp.eq v5, v7
    brif v8, block4, block5
block4:
    return v6
block5:
    v9 = iconst.i32 1
    v10 = iadd v6, v9
    return v10
}
"#;
    let mut module = keel_ir::parse(source).unwrap();
    let before = module.to_string();
    keel_opt::run_passes_for_target(
        &mut module,
        &["thread-constant-edges"],
        keel_opt::VectorTarget::X86Sse2,
    )
    .unwrap();
    keel_ir::verify_module(&module).unwrap();
    assert_ne!(module.to_string(), before);
    let f = &module.functions[0];
    assert_eq!(execute(f, &[1, 41, 7, 63]), 41);
    assert_eq!(execute(f, &[0, 41, 0, 63]), 63);
    assert_eq!(execute(f, &[0, 41, u32::MAX as u64, 63]), 64);
}

#[test]
fn threads_a_boolean_join_into_the_original_comparison_on_both_targets() {
    let source = r#"
func @f(i8, i32, i32, i32) -> i32 {
block0(v0: i8, v1: i32, v2: i32, v3: i32):
    brif v0, block1, block2
block1:
    v4 = iconst.i32 0
    jump block3(v4, v3)
block2:
    v5 = icmp.ult v1, v2
    v6 = uext.i32 v5
    jump block3(v6, v1)
block3(v7: i32, v8: i32):
    brif v7, block4, block5
block4:
    return v8
block5:
    v9 = iconst.i32 1
    v10 = iadd v8, v9
    return v10
}
"#;
    for target in [
        keel_opt::VectorTarget::Aarch64Neon,
        keel_opt::VectorTarget::X86Sse2,
    ] {
        let mut module = keel_ir::parse(source).unwrap();
        keel_opt::run_passes_for_target(&mut module, &["thread-boolean-edges"], target).unwrap();
        keel_ir::verify_module(&module).unwrap();
        let f = &module.functions[0];
        let ir = f.to_string();
        assert!(ir.contains("brif v5,"), "{ir}");
        assert!(!ir.contains("uext.i32") && !ir.contains("brif v7,"), "{ir}");
        assert_eq!(execute(f, &[1, 41, 7, 63]), 64);
        assert_eq!(execute(f, &[0, 41, 63, 7]), 41);
        assert_eq!(execute(f, &[0, 41, 7, 63]), 42);
    }
}

#[test]
fn threads_a_boolean_join_that_compares_the_boolean() {
    // Two joined tests as a front end writes `flag != true`. The second join
    // and the last block read the constant of the first.
    let template = r#"
func @f(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64):
    v3 = icmp.eq v0, v1
    brif v3, block1, block2
block1:
    v4 = iconst.i8 TRUE
    jump block4(v4)
block2:
    v5 = icmp.uge v0, v2
    WIDEN
block4(v6: TYPE):
    v7 = iconst.TYPE CONST
    v8 = icmp.COND v6, v7
    brif v8, block5(v7), block6
block5(v9: TYPE):
    v10 = uext.i64 v9
    return v10
block6:
    v11 = iconst.i64 40
    v12 = uext.i64 v7
    v13 = iadd v11, v12
    return v13
}
"#;
    for (cond, constant) in [("eq", 0), ("ne", 0), ("eq", 1), ("ne", 1), ("eq", 2)] {
        for (ty, widen) in [
            ("i8", "jump block4(v5)"),
            ("i32", "v20 = uext.i32 v5\n jump block4(v20)"),
            ("i32", "v20 = sext.i32 v5\n jump block4(v20)"),
        ] {
            let source = template
                .replace("v4 = iconst.i8 TRUE", &format!("v4 = iconst.{ty} 1"))
                .replace("WIDEN", widen)
                .replace("TYPE", ty)
                .replace("CONST", &constant.to_string())
                .replace("COND", cond);
            let before = keel_ir::parse(&source).unwrap();
            keel_ir::verify_module(&before).unwrap();
            let mut after = before.clone();
            keel_opt::run_passes_for_target(
                &mut after,
                &["thread-boolean-edges"],
                keel_opt::VectorTarget::Aarch64Neon,
            )
            .unwrap();
            keel_ir::verify_module(&after).unwrap();
            // A sign-extended flag is 0 or -1, so only zero tests it.
            let threads = constant == 0 || constant == 1 && !widen.contains("sext");
            let text = after.to_string();
            assert_eq!(text.matches("icmp").count() == 2, threads, "{source}{text}");
            for input in [[3, 3, 9], [3, 4, 3], [3, 4, 4], [9, 4, 4], [0, 1, 0]] {
                assert_eq!(
                    execute(&before.functions[0], &input),
                    execute(&after.functions[0], &input),
                    "{input:?} {source}{text}"
                );
            }
        }
    }
}

#[test]
fn boolean_threading_keeps_nonlocal_comparisons_self_edges_and_merged_users() {
    let local = "func @f(i32, i32) -> i32 {
        block0(v0: i32, v1: i32):
            v2 = icmp.ult v0, v1
            jump block1(v2, v0)
        block1(v3: i8, v4: i32):
            brif v3, block2, block3
        block2:
            return v4
        block3:
            return v1
        }";
    for source in [
        local.replace("return v1", "return v1\nblock4:\n return v4"),
        local.replace("jump block1", "jump block4\nblock4:\n jump block1"),
        local
            .replace("brif v3, block2", "brif v3, block1(v3, v4)")
            .replace("return v4", "return v0"),
        local
            .replace("return v4", "jump block4")
            .replace("return v1", "jump block4\nblock4:\n return v4"),
    ] {
        let mut m = keel_ir::parse(&source).unwrap();
        keel_ir::verify_module(&m).unwrap();
        let before = m.to_string();
        keel_opt::run_passes_for_target(
            &mut m,
            &["thread-boolean-edges"],
            keel_opt::VectorTarget::Aarch64Neon,
        )
        .unwrap();
        assert_eq!(m.to_string(), before);
    }
}

#[test]
fn threads_a_backedge_with_an_escaping_payload() {
    let source = r#"
func @f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = iconst.i8 1
    v3 = iconst.i8 0
    jump block1(v2, v0, v1)
block1(v4: i8, v5: i64, v6: i64):
    brif v4, block2, block3
block2:
    v7 = iconst.i64 1
    v8 = isub v5, v7
    brif v8, block1(v2, v8, v6), block1(v3, v8, v6)
block3:
    return v6
}
"#;
    let mut module = keel_ir::parse(source).unwrap();
    keel_opt::run_passes_for_target(
        &mut module,
        &["thread-constant-edges"],
        keel_opt::VectorTarget::X86Sse2,
    )
    .unwrap();
    keel_ir::verify_module(&module).unwrap();
    let f = &module.functions[0];
    assert_eq!(execute(f, &[1, 93]), 93);
    assert_eq!(execute(f, &[5, u64::MAX]), u64::MAX);
}

#[test]
fn keeps_status_join_when_its_payload_is_used_after_a_second_merge() {
    let source = r#"
func @f(i8, i8, i64, i64) -> i64 {
block0(v0: i8, v1: i8, v2: i64, v3: i64):
    brif v0, block1, block2
block1:
    v4 = iconst.i8 1
    jump block3(v4, v2)
block2:
    jump block3(v1, v3)
block3(v5: i8, v6: i64):
    brif v5, block4, block5
block4:
    jump block6
block5:
    jump block6
block6:
    return v6
}
"#;
    let mut module = keel_ir::parse(source).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let before = module.to_string();
    keel_opt::run_passes_for_target(
        &mut module,
        &["thread-constant-edges"],
        keel_opt::VectorTarget::X86Sse2,
    )
    .unwrap();
    assert_eq!(module.to_string(), before);
}

#[test]
fn x86_terminal_merging_passes_the_selected_external_values() {
    let source = r#"
func @f(i64,i64,i8)->i64 {
block0(v0:i64,v1:i64,v2:i8):
    brif v2, block1, block2
block1:
    v3 = iconst.i64 7
    v4 = imul v0, v3
    v5 = iadd v4, v0
    v6 = xor v5, v3
    return v6
block2:
    v7 = iconst.i64 7
    v8 = imul v1, v7
    v9 = iadd v8, v1
    v10 = xor v9, v7
    return v10
}
"#;
    let mut m = keel_ir::parse(source).unwrap();
    keel_opt::run_passes_for_target(
        &mut m,
        &["terminal-merge-size"],
        keel_opt::VectorTarget::X86Sse2,
    )
    .unwrap();
    keel_ir::verify_module(&m).unwrap();
    let f = &m.functions[0];
    assert_eq!(f.to_string().matches(" = imul ").count(), 1, "{f}");
    for (a, b) in [(3u64, 0), (u64::MAX, 31)] {
        assert_eq!(execute(f, &[a, b, 0]), b.wrapping_mul(8) ^ 7);
        assert_eq!(execute(f, &[a, b, 1]), a.wrapping_mul(8) ^ 7);
    }
}

#[test]
fn x86_size_merges_trapping_terminal_arithmetic_on_either_path() {
    let source = r#"
func @remainder(i32, i32, i8) -> i32 {
block0(v0: i32, v1: i32, v2: i8):
    brif v2, block1, block2
block1:
    v3 = urem v0, v1
    return v3
block2:
    v4 = urem v0, v1
    return v4
}
"#;
    let mut module = keel_ir::parse(source).unwrap();
    keel_opt::run_passes_for_target(
        &mut module,
        &["terminal-merge-size"],
        keel_opt::VectorTarget::X86Sse2,
    )
    .unwrap();
    keel_ir::verify_module(&module).unwrap();
    let function = &module.functions[0];
    assert_eq!(function.to_string().matches(" = urem ").count(), 1);
    assert_eq!(execute(function, &[37, 8, 0]), 5);
    assert_eq!(execute(function, &[37, 8, 1]), 5);
}

#[test]
fn size_stack_cleanup_removes_only_countdowns_with_no_live_results() {
    let source = r#"
func @f(i32) -> i32 {
    ss0 = stack_slot 4, align 4
block0(v0:i32):
    jump block1(v0)
block1(v1:i32):
    v2 = iconst.i32 1
    v3 = isub v1, v2
    brif v1, block1(v3), block2
block2:
    return v0
}
"#;
    let with_result = source.replace("return v0", "return v1");
    for (source, kept) in [(source, false), (with_result.as_str(), true)] {
        let mut m = keel_ir::parse(source).unwrap();
        keel_opt::run_passes_for_target(
            &mut m,
            &["stack-cleanup-size"],
            keel_opt::VectorTarget::X86Sse2,
        )
        .unwrap();
        keel_ir::verify_module(&m).unwrap();
        let f = &m.functions[0];
        assert_eq!(f.to_string().contains(" isub "), kept, "{f}");
        for count in [0, 7, 29] {
            assert_eq!(execute(f, &[count]), if kept { 0 } else { count });
        }
    }
}

#[test]
fn terminal_merging_keeps_call_contracts_and_producer_facts_separate() {
    use keel_ir::{CallContract, InstData, ValueFacts};
    let source = "decl @poll(i64)->i64\nfunc @f(i64,i8)->i64 {\nblock0(v0:i64,v1:i8):\n brif v1,block1,block2\nblock1:\n v2=call @poll(v0)\n return v2\nblock2:\n v3=call @poll(v0)\n return v3\n}";
    for facts in [false, true] {
        let mut m = keel_ir::parse(source).unwrap();
        let f = &mut m.functions[0];
        let call = f
            .layout_insts()
            .find_map(|(_, i)| matches!(f.inst_data(i), InstData::Call { .. }).then_some(i))
            .unwrap();
        if facts {
            f.set_inst_facts(
                call,
                ValueFacts {
                    range: Some(keel_ir::IntegerRange { lower: 0, upper: 7 }),
                    ..ValueFacts::default()
                },
            )
            .unwrap();
        } else {
            f.set_call_contract(
                call,
                CallContract {
                    nofree: true,
                    ..CallContract::default()
                },
            )
            .unwrap();
        }
        keel_ir::verify_module(&m).unwrap();
        let before = m.to_string();
        keel_opt::run_passes(&mut m, &["terminal-merge"]).unwrap();
        assert_eq!(m.to_string(), before);
    }
}

#[test]
fn switch_membership_checks_the_full_index_and_preserves_edge_arguments() {
    let source = "func @f(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64):
    switch v0, block1(v2), [2: block1(v1), 4: block1(v1), 7: block1(v1), 9: block1(v1)]
block1(v3: i64):
    return v3
}";
    for (source, converts) in [
        (source.to_owned(), true),
        (
            source.replace(
                "2: block1(v1), 4: block1(v1), 7: block1(v1), 9:",
                "56: block1(v1), 58: block1(v1), 61: block1(v1), 63:",
            ),
            true,
        ),
        (source.replace("9: block1(v1)", "9: block1(v2)"), false),
        (source.replace("9: block1(v1)", "64: block1(v1)"), false),
    ] {
        let original = keel_ir::parse(&source).unwrap();
        let mut optimized = original.clone();
        keel_opt::Pipeline::named(&["switch-membership"])
            .unwrap()
            .context(keel_opt::VectorTarget::X86Sse2.into())
            .run(&mut optimized)
            .unwrap();
        keel_ir::verify_module(&optimized).unwrap();
        assert_eq!(optimized.to_string().contains("ushr"), converts);
        for index in (0..70).chain([1 << 32 | 2, (1 << 63) | 7, u64::MAX]) {
            assert_eq!(
                execute(&optimized.functions[0], &[index, 23, 97]),
                execute(&original.functions[0], &[index, 23, 97]),
                "index {index:#x}, source {source}",
            );
        }
    }
}

#[test]
fn thread_entry_status_handles_i128_zero_and_nonzero_correctly() {
    for (imm, expected_fast) in [(0, 20), (1, 10)] {
        let src = format!(
            "decl @slow() -> i128
func @f(i8) -> i64 {{
block0(v0: i8):
    brif v0, block1, block2
block1:
    v1 = call @slow()
    jump block3(v1)
block2:
    v2 = iconst.i128 {imm}
    jump block3(v2)
block3(v3: i128):
    brif v3, block4, block5
block4:
    v4 = iconst.i64 10
    return v4
block5:
    v5 = iconst.i64 20
    return v5
}}"
        );
        let original = keel_ir::parse(&src).unwrap();
        let optimized = optimize(&src);
        assert_eq!(execute(&original.functions[0], &[0]), expected_fast);
        assert_eq!(execute(&optimized.functions[0], &[0]), expected_fast);
    }
}

#[test]
fn constant_threading_routes_an_invoke_edge_and_keeps_its_arguments() {
    // The first invoke passes a constant status and its own result to the
    // join, so its normal edge goes straight to block4, which needs the
    // result as a new parameter. The second passes its result as the
    // status and stays on the join. Both keep the argument of the shared
    // landing pad.
    let source = "decl @personality()
decl @sink(i64) nounwind
func @may(i64) -> i64 noinline {
block0(v0: i64):
    v1 = iconst.i64 3
    v2 = imul v0, v1
    return v2
}
func @f(i64, i64) -> i64 personality @personality {
block0(v0: i64, v1: i64):
    v2 = iconst.i64 0
    v3 = icmp.ult v0, v1
    brif v3, block1, block2
block1:
    v4 = invoke @may(v0), block3(v2, v4), block6(v0)
block2:
    v5 = invoke @may(v1), block3(v5, v1), block6(v1)
block3(v6: i64, v7: i64):
    v8 = iconst.i64 0
    v9 = icmp.eq v6, v8
    brif v9, block4, block5
block4:
    v10 = iadd v7, v0
    return v10
block5:
    v11 = isub v6, v7
    return v11
block6(v12: i64):
    v13, v14 = landingpad cleanup
    call @sink(v12)
    return v12
}";
    let original = keel_ir::parse(source).unwrap();
    keel_ir::verify_module(&original).unwrap();
    let mut module = original.clone();
    keel_opt::run_passes_for_target(
        &mut module,
        &["thread-constant-edges"],
        keel_opt::VectorTarget::X86Sse2,
    )
    .unwrap();
    keel_ir::verify_module(&module).unwrap();
    let ir = module.functions[1].to_string();
    assert!(
        ir.contains("invoke @may(v0), block4(v4), block6(v0)"),
        "{ir}"
    );
    assert!(
        ir.contains("invoke @may(v1), block3(v5, v1), block6(v1)"),
        "{ir}"
    );
    let run = |module: &keel_ir::Module, args: [u64; 2]| {
        let args = args.map(keel_ir_interp::Val::I64);
        match keel_ir_interp::Interpreter::new(module).call("f", &args) {
            keel_ir_interp::Outcome::Return(values) => values[0].as_u128().unwrap(),
            other => panic!("{other:?}"),
        }
    };
    for args in [[1, 2], [2, 1], [0, 0], [5, 0]] {
        assert_eq!(run(&module, args), run(&original, args), "{args:?}");
    }
}

#[test]
fn boolean_threading_carries_a_parameter_into_a_block_with_an_invoke_and_its_landing_pad() {
    // No invoke passes an argument here, so none enters the join or a
    // successor that only the join enters. The bypass moves v5 into a
    // parameter of block3, which the invoke there and its landing pad read
    // by dominance. The first invoke's result still dominates its uses.
    let source = "decl @personality()
decl @sink(i64) nounwind
func @may(i64) -> i64 noinline {
block0(v0: i64):
    v1 = iconst.i64 3
    v2 = imul v0, v1
    return v2
}
func @f(i64, i64) -> i64 personality @personality {
block0(v0: i64, v1: i64):
    v2 = invoke @may(v0), block1, block6
block1:
    v3 = icmp.ult v2, v1
    jump block2(v3, v2)
block2(v4: i8, v5: i64):
    brif v4, block3, block4
block3:
    v6 = invoke @may(v5), block5, block7
block4:
    return v1
block5:
    v7 = iadd v6, v2
    return v7
block6:
    v8, v9 = landingpad cleanup
    call @sink(v0)
    return v0
block7:
    v10, v11 = landingpad cleanup
    call @sink(v5)
    return v5
}";
    let original = keel_ir::parse(source).unwrap();
    keel_ir::verify_module(&original).unwrap();
    let mut module = original.clone();
    keel_opt::run_passes_for_target(
        &mut module,
        &["thread-boolean-edges"],
        keel_opt::VectorTarget::Aarch64Neon,
    )
    .unwrap();
    keel_ir::verify_module(&module).unwrap();
    let f = &module.functions[1];
    let ir = f.to_string();
    assert!(ir.contains("brif v3,") && !ir.contains("brif v4,"), "{ir}");
    assert_eq!(ir.matches("invoke @may(").count(), 2, "{ir}");
    let pad_reads = |f: &keel_ir::Function| {
        f.layout_insts()
            .filter_map(|(_, i)| match f.inst_data(i) {
                keel_ir::InstData::Call { args, .. } => Some(f.resolve(args[0])),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    // The second landing pad reads the new parameter of the invoke's block.
    let reads = pad_reads(f);
    assert_eq!(reads.len(), 2, "{ir}");
    assert!(
        matches!(f.value_def(reads[1]), keel_ir::ValueDef::Param(..)),
        "{ir}"
    );
    use keel_ir_interp::{Interpreter, Outcome, Val};
    for (a, b) in [(1u64, 9u64), (3, 9), (5, 0), (0, 1)] {
        let run = |m: &keel_ir::Module| match Interpreter::new(m)
            .call("f", &[Val::I64(a), Val::I64(b)])
        {
            Outcome::Return(values) => values[0].as_u128().unwrap() as u64,
            other => panic!("{other:?}"),
        };
        let expected = if 3 * a < b { 12 * a } else { b };
        assert_eq!(run(&original), expected);
        assert_eq!(run(&module), expected);
    }
}

#[test]
fn terminal_merging_ignores_a_personality_but_not_an_invoke() {
    // A personality without an invoke or a landing pad changes no edge:
    // every call is a plain call, and an exception from one leaves the
    // function from either copy of the block.
    let plain = "decl @p()
decl @g(i64) -> i64
func @f(i64, i8) -> i64 personality @p {
block0(v0: i64, v1: i8):
    brif v1, block1, block2
block1:
    v2 = iconst.i64 1
    v3 = iadd v0, v2
    return v3
block2:
    v4 = iconst.i64 1
    v5 = iadd v0, v4
    return v5
}";
    let mut m = keel_ir::parse(plain).unwrap();
    keel_ir::verify_module(&m).unwrap();
    keel_opt::run_passes(&mut m, &["terminal-merge"]).unwrap();
    keel_ir::verify_module(&m).unwrap();
    let ir = m.functions[0].to_string();
    assert_eq!(ir.matches("iadd").count(), 1, "{ir}");
    assert!(ir.contains("personality @p"), "{ir}");
    for gate in [0, 1] {
        assert_eq!(execute(&m.functions[0], &[41, gate]), 42);
    }

    let invoked = plain
        .replace(
            "    brif v1, block1, block2",
            "    v6 = invoke @g(v0), block3, block4\nblock3:\n    brif v1, block1, block2",
        )
        .replace(
            "\n}",
            "\nblock4:\n    v7, v8 = landingpad cleanup\n    return v0\n}",
        );
    let mut m = keel_ir::parse(&invoked).unwrap();
    keel_ir::verify_module(&m).unwrap();
    let before = m.to_string();
    keel_opt::run_passes(&mut m, &["terminal-merge"]).unwrap();
    assert_eq!(m.to_string(), before);
}

#[test]
fn loop_tag_can_stay_set_or_reset_through_a_shared_latch() {
    let source = "func @f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
 v2 = iconst.i8 0
 v3 = iconst.i64 0
 jump block1(v3, v3, v2)
block1(v4: i64, v5: i64, v6: i8):
 v7 = icmp.ult v4, v0
 brif v7, block2, block6
block2:
 v8 = iconst.i8 1
 v9 = icmp.eq v6, v8
 brif v9, block3, block4
block3:
 v10 = icmp.ult v4, v1
 brif v10, block5(v5,v6), block4
block4:
 v11 = iadd v5, v4
 v12 = iconst.i8 1
 jump block5(v11, v12)
block5(v13: i64, v14: i8):
 v15 = iconst.i64 1
 v16 = iadd v4, v15
 jump block1(v16, v13, v14)
block6:
 return v5
}";
    for (set, expected) in [("v12", true), ("v2", false)] {
        let src = source.replace("block5(v11, v12)", &format!("block5(v11, {set})"));
        let before = keel_ir::parse(&src).unwrap();
        let mut after = before.clone();
        keel_opt::run_passes_for_target(
            &mut after,
            &["thread-boolean-edges"],
            keel_opt::VectorTarget::Aarch64Neon,
        )
        .unwrap();
        keel_ir::verify_module(&after).unwrap();
        assert_eq!(!after.to_string().contains("icmp.eq"), expected, "{after}");
        for args in [[0, 0], [1, 1], [8, 0], [8, 5], [8, 8]] {
            assert_eq!(
                execute(&before.functions[0], &args),
                execute(&after.functions[0], &args)
            );
        }
    }
}

#[test]
fn guarded_loop_tests_a_runtime_tag_only_on_entry() {
    let source = "func @f(i64, i8) -> i64 {
block0(v0: i64, v1: i8):
 v2 = iconst.i64 0
 v3 = iconst.i64 1
 jump block1(v2, v2, v1)
block1(v4: i64, v5: i64, v6: i8):
 v7 = icmp.ugt v0, v4
 brif v7, block2, block5
block2:
 v8 = iconst.i8 1
 v9 = icmp.eq v6, v8
 brif v9, block4(v5), block3
block3:
 v10 = iadd v5, v3
 jump block4(v10)
block4(v11: i64):
 v12 = iadd v4, v3
 v13 = iconst.i8 2
 jump block1(v12, v11, v13)
block5:
 v14 = uext.i64 v6
 v15 = iadd v5, v14
 return v15
}";
    let guarded = source.replace(
        " jump block1(v2, v2, v1)",
        " v16 = icmp.eq v0, v2
 brif v16, block7, block6(v3)
block7:
 v19 = uext.i64 v1
 jump block6(v19)
block6(v17: i64):
 v18 = trunc.i8 v17
 jump block1(v2, v2, v18)",
    );
    for (src, peel) in [(source, false), (guarded.as_str(), true)] {
        let before = keel_ir::parse(src).unwrap();
        let mut after = before.clone();
        keel_opt::run_passes_for_target(
            &mut after,
            &["thread-boolean-edges"],
            keel_opt::VectorTarget::Aarch64Neon,
        )
        .unwrap();
        keel_ir::verify_module(&after).unwrap();
        let f = &after.functions[0];
        let cfg = keel_ir::dominators::ControlFlowGraph::compute(f);
        let dom = keel_ir::dominators::DominatorTree::compute(f, &cfg);
        let loops = keel_ir::loops::LoopInfo::compute(f, &cfg, &dom);
        assert!(loops.loops().next().is_some(), "{after}");
        let in_loop = f.layout_insts().any(|(block, i)| {
            loops.depth(block) != 0
                && matches!(
                    f.inst_data(i),
                    keel_ir::InstData::Icmp {
                        cond: keel_ir::IntCC::Eq,
                        ..
                    }
                )
        });
        assert_eq!(in_loop, !peel, "{after}");
        for len in [0, 1, 4] {
            for tag in [0, 1, 2, 255] {
                let args = [len, tag];
                let initial = if peel && len != 0 { 1 } else { tag };
                let expected = if len == 0 {
                    initial
                } else {
                    len + 2 - u64::from(initial == 1)
                };
                for m in [&before, &after] {
                    assert_eq!(execute(&m.functions[0], &args), expected, "{m}");
                }
            }
        }
    }
}

#[test]
fn recursive_result_can_skip_masking_only_when_zero_tag_implies_null() {
    use keel_ir_interp::{Interpreter, Outcome, Val};
    let source = "func @f(i64, ptr) -> (i64, ptr) cc(fast) local {
block0(v0: i64, v1: ptr):
 v2 = iconst.i64 0
 v3 = inttoptr.ptr v2
 v4 = iconst.i64 1
 brif v0, block1, block2(v2, v3)
block1:
 v5 = isub v0, v4
 v6, v7 = call @f(v5, v1)
 v8 = select v6, v7, v3
 jump block2(v4, v8)
block2(v9: i64, v10: ptr):
 return v9, v10
}";
    for (ir, keep) in [
        (source.to_owned(), false),
        (source.replace("block2(v2, v3)", "block2(v2, v1)"), true),
        (source.replace("select v6, v7", "select v6, v1"), true),
    ] {
        let before = keel_ir::parse(&ir).unwrap();
        let mut after = before.clone();
        keel_opt::run_passes_for_target(
            &mut after,
            &["thread-boolean-edges"],
            keel_opt::VectorTarget::Aarch64Neon,
        )
        .unwrap();
        keel_ir::verify_module(&after).unwrap();
        assert_eq!(after.to_string().contains("select "), keep, "{after}");
        for n in [0, 1, 3] {
            let run =
                |m: &keel_ir::Module| Interpreter::new(m).call("f", &[Val::I64(n), Val::Ptr(42)]);
            let result = run(&after);
            assert!(matches!(result, Outcome::Return(_)), "{result:?}");
            assert_eq!(result, run(&before));
        }
    }
}

#[test]
fn recursive_failure_forwards_only_a_proven_one_tag() {
    use keel_ir_interp::{Interpreter, Outcome, Val};
    let direct = "func @f(i64, ptr) -> (i64, ptr) cc(fast) local {
block0(v0: i64, v1: ptr):
 v2 = iconst.i64 0
 v3 = inttoptr.ptr v2
 v4 = iconst.i64 1
 brif v0, block1, block2(v4, v1)
block1:
 v5 = isub v0, v4
 v6, v7 = call @f(v5, v1)
 brif v6, block2(v4, v7), block2(v2, v3)
block2(v9: i64, v10: ptr):
 return v9, v10
}";
    let masked = direct.replace(
        "brif v6, block2(v4, v7), block2(v2, v3)",
        "v8 = select v6, v7, v3
 v11 = ptrtoint.i64 v8
 v12 = icmp.ne v11, v2
 brif v12, block3, block2(v2, v3)
block3:
 jump block2(v4, v8)",
    );
    for (ir, forward) in [
        (direct.to_owned(), true),
        (masked.clone(), true),
        (
            direct
                .replace(" brif v0", " v13 = iconst.i64 2\n brif v0")
                .replace("block2(v4, v1)", "block2(v13, v1)"),
            false,
        ),
        (masked.replace("icmp.ne", "icmp.eq"), false),
        (
            masked.replace("block3, block2(v2, v3)", "block3, block3"),
            false,
        ),
    ] {
        let before = keel_ir::parse(&ir).unwrap();
        keel_ir::verify_module(&before).unwrap();
        let mut after = before.clone();
        keel_opt::run_passes_for_target(
            &mut after,
            &["thread-boolean-edges"],
            keel_opt::VectorTarget::Aarch64Neon,
        )
        .unwrap();
        keel_ir::verify_module(&after).unwrap();
        let f = &after.functions[0];
        let call = f
            .layout_insts()
            .find(|&(_, i)| matches!(f.inst_data(i), keel_ir::InstData::Call { .. }))
            .unwrap()
            .1;
        let tag = f.first_result(call);
        let forwarded = f.layout_insts().any(|(_, i)| {
            f.inst_data(i)
                .branch_dests()
                .iter()
                .any(|dest| dest.args.first() == Some(&tag))
        });
        assert_eq!(forwarded, forward, "{after}");
        for n in [0, 1, 3] {
            for p in [0, 42] {
                let run = |m: &keel_ir::Module| {
                    Interpreter::new(m).call("f", &[Val::I64(n), Val::Ptr(p)])
                };
                let result = run(&after);
                assert!(matches!(result, Outcome::Return(_)), "{result:?}");
                assert_eq!(result, run(&before));
            }
        }
    }
}
