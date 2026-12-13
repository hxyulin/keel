use super::*;
use crate::regalloc::{
    Pools, RegisterAllocator, baseline_allocation, build_intervals, transfer_tests,
};
use crate::select::Selection;

const ACROSS_CALL: &str = r#"
decl @touch()
func @f(ptr,i64) -> i64 {
block0(v0:ptr,v1:i64):
 v2=load.i64 v0
 v3=load.i64 v0
 v4=load.i64 v0
 v5=load.i64 v0
 call @touch()
 v6=iadd v2,v1
 return v6
}
"#;

fn pools() -> Pools<'static> {
    Pools {
        caller_saved: &[],
        callee_saved: &[19],
        float_caller_saved: &[],
        float_callee_saved: &[],
    }
}

// Keep the second argument in a register and force everything else to stack.
// This makes owner displacement necessary rather than relying on scan choices.
fn forced_homes(input: &AllocationInput<'_>) -> (Allocation, Vec<Interval>) {
    let f = input.func;
    let cfg = ControlFlowGraph::compute(f);
    let order = cfg.reverse_postorder(f);
    let intervals = build_intervals(
        f,
        &cfg,
        &order,
        input.is_call,
        input.returns_twice,
        input.selection,
    );
    let mut locs = [vec![None; f.num_values()], vec![None; f.num_values()]];
    let mut slots = 0;
    for interval in &intervals {
        locs[interval.half][interval.value.index()] = Some(Loc::Stack(slots));
        slots += interval.spill_units;
    }
    let owner = f.block_params(f.entry_block().unwrap())[1];
    locs[0][owner.index()] = Some(Loc::Reg(19));
    (
        baseline_allocation(order, locs, slots, input.pools),
        intervals,
    )
}

#[test]
fn loop_split_reloads_at_reentry_and_preserves_the_spill_on_call_paths() {
    let module = keel_ir::parse(
        r#"
decl @touch()
func @f(ptr,i64) -> i64 {
entry(v0:ptr,v1:i64):
 v2=iconst.i64 0
 jump preheader(v1)
preheader(v3:i64):
 jump header(v3,v2)
header(v4:i64,v5:i64):
 v6=load.i64 volatile v0
 v7=icmp.eq v6,v2
 brif v7,slow(v4),latch
latch:
 v8=iconst.i64 1
 v9=isub v4,v8
 v10=iadd v5,v6
 v11=icmp.ne v9,v2
 brif v11,header(v9,v10),exit(v10)
slow(v12:i64):
 call @touch()
 jump preheader(v12)
exit(v13:i64):
 v14=load.i64 volatile v0
 v15=iadd v13,v14
 return v15
}
"#,
    )
    .unwrap();
    let func = &module.functions[0];
    let mut selection = Selection::default();
    selection.segment_gprs = 1;
    let pools = Pools {
        caller_saved: &[9],
        ..pools()
    };
    let input = AllocationInput {
        func,
        selection: &selection,
        pools: &pools,
        is_call: &|data| matches!(data, InstData::Call { .. }),
        returns_twice: &|_| false,
    };
    let (mut allocation, intervals) = forced_homes(&input);
    let cfg = ControlFlowGraph::compute(func);
    let weights = weighted::block_weights(func, &cfg, &allocation.order);
    let preheader = cfg.succs(func.entry_block().unwrap())[0];
    let header = cfg.succs(preheader)[0];
    let entry = *func.block_insts(preheader).last().unwrap();
    let address = func.block_params(func.entry_block().unwrap())[0];
    let counter = func.block_params(header)[0];
    // Give the normal caller-saved register to a loop parameter, so the
    // invariant can use only the target's loop-only register.
    allocation.locs[0][counter.index()] = Some(Loc::Reg(9));
    let slots = allocation.spill_slots;
    crate::regalloc::loop_cache::repair(&input, &mut allocation, &intervals, &cfg, &weights, &[]);
    assert_eq!(
        allocation.edits.edge(entry, 0),
        &[(Loc::Reg(0), allocation.loc(address).unwrap())]
    );
    assert_eq!(allocation.edits.block_gpr_reservations[&header], 1);
    assert_eq!(allocation.spill_slots, slots);
    allocation.validate(&input).unwrap();
    for seed in 0..32 {
        transfer_tests::check_with_clobbers(&input, &allocation, seed, |inst, clobber| {
            if (input.is_call)(func.inst_data(inst)) {
                clobber(Loc::Reg(0));
            }
        });
    }
}

#[test]
fn restores_owner_before_call_and_keeps_parallel_sources() {
    let module = keel_ir::parse(ACROSS_CALL).unwrap();
    let selection = crate::select::Selection::default();
    let pools = pools();
    let input = AllocationInput {
        func: &module.functions[0],
        selection: &selection,
        pools: &pools,
        is_call: &|d| matches!(d, InstData::Call { .. }),
        returns_twice: &|_| false,
    };
    let (baseline, intervals) = forced_homes(&input);
    let actual = repair(&input, baseline, &intervals, &[]);
    assert!(
        !actual.edits.is_empty(),
        "forced homes must require displacement"
    );
    actual.validate(&input).unwrap();
    for seed in 0..16 {
        transfer_tests::check(&input, &actual, seed);
    }
}

#[test]
fn preserves_existing_edits_and_limits_displacement_to_candidate_uses() {
    let module = keel_ir::parse(
        r#"
func @f(ptr,i64) -> i64 {
block0(v0:ptr,v1:i64):
 v2=load.i64 v0
 v3=load.i64 v0
 v4=load.i64 v0
 v5=load.i64 v0
 jump block1
block1:
 v11=iadd v1,v1
 v6=load.i64 v0
 v7=load.i64 v0
 v8=load.i64 v0
 v9=load.i64 v0
 v10=iadd v9,v11
 v12=iadd v10,v1
 return v12
}
"#,
    )
    .unwrap();
    let f = &module.functions[0];
    let selection = crate::select::Selection::default();
    let pools = pools();
    let input = AllocationInput {
        func: f,
        selection: &selection,
        pools: &pools,
        is_call: &|_| false,
        returns_twice: &|_| false,
    };
    let (mut baseline, intervals) = forced_homes(&input);
    let slots = baseline.spill_slots;
    let pointer = f.block_params(f.entry_block().unwrap())[0];
    let first = f.block_insts(baseline.order[0])[0];
    let prefix = f.block_insts(baseline.order[1])[0];
    let second = f.block_insts(baseline.order[1])[1];
    let home = baseline.loc(pointer).unwrap();
    baseline
        .edits
        .instruction_mut(first)
        .uses
        .push((ValuePart::low(pointer), home));
    let actual = repair(&input, baseline, &intervals, &[]);
    assert_eq!(
        actual.spill_slots,
        slots + 1,
        "second block must displace an owner"
    );
    assert!(
        actual.edits.instruction_index(prefix).is_none(),
        "owner use before candidate window must remain unchanged"
    );
    let existing = actual
        .edits
        .instruction(actual.edits.instruction_index(first).unwrap());
    assert!(existing.before.is_empty());
    assert_eq!(existing.uses, [(ValuePart::low(pointer), home)]);
    assert_eq!(
        actual
            .edits
            .instruction(actual.edits.instruction_index(second).unwrap())
            .before
            .len(),
        2
    );
    actual.validate(&input).unwrap();
    for seed in 0..16 {
        transfer_tests::check(&input, &actual, seed);
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
fn emitted_owner_save_restore_matches_native_oracle() {
    use crate::regalloc::RegisterAllocator;
    struct Forced;
    impl RegisterAllocator for Forced {
        fn name(&self) -> &'static str {
            "forced-region"
        }
        fn allocate(&self, input: &AllocationInput<'_>) -> Allocation {
            let (baseline, intervals) = forced_homes(input);
            let actual = repair(input, baseline, &intervals, &[]);
            assert!(
                !actual.edits.is_empty(),
                "native oracle must execute displacement"
            );
            actual
        }
    }
    let module = keel_ir::parse(ACROSS_CALL).unwrap();
    let pipeline = crate::CodegenPipeline {
        selector: &crate::SelectionTier::Full,
        allocator: &Forced,
    };
    let text = crate::compile_with_pipeline(&module, crate::Target::Aarch64AppleDarwin, &pipeline)
        .unwrap();
    let dir = keel_test_support::TempDir::new("region-native");
    std::fs::write(dir.join("f.s"), text).unwrap();
    std::fs::write(
        dir.join("driver.c"),
        r#"
typedef unsigned long long U;
U f(U *, U);
void touch(void) {
    __asm__ volatile("mov x9,#0\nmov x10,#0" ::: "x9", "x10");
}
int main(void) {
    for (U i = 0; i < 1000; i++) {
        U p = i * 17;
        if (f(&p, i) != i * 18) return 1;
    }
    return 0;
}
"#,
    )
    .unwrap();
    let linked = std::process::Command::new("clang")
        .current_dir(dir.path())
        .args(["driver.c", "f.s", "-o", "oracle"])
        .output()
        .unwrap();
    assert!(
        linked.status.success(),
        "{}",
        String::from_utf8_lossy(&linked.stderr)
    );
    assert!(
        std::process::Command::new(dir.join("oracle"))
            .status()
            .unwrap()
            .success()
    );
}

#[test]
fn bounded_segments_use_free_registers_without_an_owner_spill() {
    let module = keel_ir::parse(ACROSS_CALL).unwrap();
    let selection = crate::select::Selection::default();
    let pools = Pools {
        caller_saved: &[6],
        ..pools()
    };
    let input = AllocationInput {
        func: &module.functions[0],
        selection: &selection,
        pools: &pools,
        is_call: &|d| matches!(d, InstData::Call { .. }),
        returns_twice: &|_| false,
    };
    let (baseline, intervals) = forced_homes(&input);
    let slots = baseline.spill_slots;
    let actual = repair_free(&input, baseline, &intervals);
    assert!(!actual.edits.is_empty());
    assert_eq!(actual.spill_slots, slots);
    actual.validate(&input).unwrap();
    for seed in 0..16 {
        transfer_tests::check(&input, &actual, seed);
    }
}

#[test]
fn free_segment_does_not_overwrite_an_idle_i128_high_half() {
    let module = keel_ir::parse("func @f(ptr,i64,i128) -> i128 {\nblock0(v0:ptr,v1:i64,v2:i128):\n v3=load.i64 v0\n v4=load.i64 v0\n v5=load.i64 v0\n v6=load.i64 v0\n return v2\n}\n").unwrap();
    let selection = crate::select::Selection::default();
    let pools = Pools {
        caller_saved: &[6],
        callee_saved: &[19],
        float_caller_saved: &[],
        float_callee_saved: &[],
    };
    let input = AllocationInput {
        func: &module.functions[0],
        selection: &selection,
        pools: &pools,
        is_call: &|_| false,
        returns_twice: &|_| false,
    };
    let (mut baseline, intervals) = forced_homes(&input);
    let high = input.func.block_params(input.func.entry_block().unwrap())[2];
    baseline.locs[1][high.index()] = Some(Loc::Reg(6));
    let actual = repair_free(&input, baseline, &intervals);
    assert!(actual.edits.is_empty());
    actual.validate(&input).unwrap();
    for seed in 0..16 {
        transfer_tests::check(&input, &actual, seed);
    }
}

#[test]
fn two_reads_need_a_free_register_and_restore_stable_homes_at_call() {
    let module = keel_ir::parse("decl @touch()\nfunc @f(ptr,i64) -> i64 {\nblock0(v0:ptr,v1:i64):\n v2=load.i64 v0\n v3=load.i64 v0\n call @touch()\n v4=iadd v2,v3\n return v4\n}").unwrap();
    let selection = crate::select::Selection::default();
    for free in [false, true] {
        let pools = Pools {
            caller_saved: if free { &[6] } else { &[] },
            ..pools()
        };
        let input = AllocationInput {
            func: &module.functions[0],
            selection: &selection,
            pools: &pools,
            is_call: &|d| matches!(d, InstData::Call { .. }),
            returns_twice: &|_| false,
        };
        let (baseline, intervals) = forced_homes(&input);
        let actual = repair_free(&input, baseline, &intervals);
        assert_eq!(!actual.edits.is_empty(), free);
        actual.validate(&input).unwrap();
        for seed in 0..16 {
            transfer_tests::check(&input, &actual, seed);
        }
    }
}

#[test]
fn bounded_allocator_preserves_full_homes_and_selected_tokens() {
    // Both inputs cross the call and must spill without callee-saved registers.
    // Repeated reads before the call can use an otherwise free caller register.
    let source = "decl @touch()
func @f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    v2 = iadd v0, v1
    v3 = iadd v2, v0
    v4 = iadd v3, v0
    v5 = iadd v4, v0
    call @touch()
    v6 = iadd v5, v0
    v7 = iadd v6, v1
    return v7
}";
    let pools = Pools {
        caller_saved: &[6, 7, 8, 9],
        callee_saved: &[],
        ..pools()
    };
    for ty in ["i32", "i64"] {
        let module = keel_ir::parse(&source.replace("i64", ty)).unwrap();
        let selection = Selection::default();
        let input = AllocationInput {
            pools: &pools,
            func: &module.functions[0],
            selection: &selection,
            is_call: &|d| matches!(d, InstData::Call { .. }),
            returns_twice: &|_| false,
        };
        let full = AllocationTier::Full.allocate(&input);
        let bounded = AllocationTier::Bounded.allocate(&input);
        assert_eq!(bounded.order, full.order, "{ty}");
        assert_eq!(bounded.locs, full.locs, "{ty}");
        assert_eq!(bounded.spill_slots, full.spill_slots, "{ty}");
        assert!(!bounded.edits.is_empty(), "{ty}");
        bounded.validate(&input).unwrap();
        for seed in 0..8 {
            transfer_tests::check(&input, &bounded, seed);
        }
    }
}

// A loop header's carried values are spilled under pressure, and a join block
// only passes two of them back. With pass-through homes the join parameters
// take the header parameters' slots, so neither edge copies them.
#[test]
fn pass_through_parameters_share_their_partners_spill_homes() {
    let module = keel_ir::parse(
        "func @f(ptr,i64,i64,i64) -> i64 {
block0(v0:ptr,v1:i64,v2:i64,v3:i64):
 jump block1(v1,v2,v3)
block1(v4:i64,v5:i64,v6:i64):
 v7=load.i64 v0
 v8=load.i64 v0
 v9=load.i64 v0
 v10=iadd v7,v8
 v11=iadd v10,v9
 brif v11, block2, block3
block2:
 v12=iadd v4,v5
 jump block4(v5,v6,v12)
block3:
 v13=isub v4,v6
 jump block4(v5,v6,v13)
block4(v14:i64,v15:i64,v16:i64):
 v17=load.i64 v0
 brif v17, block1(v16,v14,v15), block5
block5:
 return v16
}",
    )
    .unwrap();
    let func = &module.functions[0];
    let selection = Selection::default();
    let pools = Pools {
        caller_saved: &[9, 10, 11],
        callee_saved: &[],
        float_caller_saved: &[],
        float_callee_saved: &[],
    };
    let input = AllocationInput {
        func,
        selection: &selection,
        pools: &pools,
        is_call: &|d| matches!(d, InstData::Call { .. }),
        returns_twice: &|_| false,
    };
    let cfg = ControlFlowGraph::compute(func);
    let (order, weights) = allocation_order(func, &cfg, AllocationTier::Full);
    let intervals = input.intervals(&cfg, &order);
    let scan = |pass_through_homes| {
        weighted::allocate(
            &input,
            order.clone(),
            &intervals,
            &weights,
            weighted::ScanOptions {
                pass_through_homes,
                ..Default::default()
            },
        )
        .0
    };
    let without = scan(false);
    let with = scan(true);
    for (param, partner) in [(14, 5), (15, 6)] {
        assert!(
            matches!(without.locs[0][partner], Some(Loc::Stack(_))),
            "the header parameter must be spilled for this test"
        );
        assert!(matches!(without.locs[0][param], Some(Loc::Reg(_))));
        assert_eq!(with.locs[0][param], with.locs[0][partner]);
    }
    let bounded = allocate(&input);
    assert_eq!(bounded.locs[0][14], bounded.locs[0][5]);
    bounded.validate(&input).unwrap();
    for seed in 0..32 {
        transfer_tests::check(&input, &bounded, seed);
    }
}

#[test]
fn dispatch_forwarder_coalesces_the_complete_path() {
    let module = keel_ir::parse(
        "decl @next(i64) -> i64
func @dispatch(i64,i64) -> i64 {
entry(v0:i64,v1:i64):
 jump dispatch(v1)
dispatch(v2:i64):
 v3=call @next(v0)
 switch v3, done, [0: forward(v2), 1: left, 2: middle, 3: right]
left:
 v4=call @next(v3)
 jump forward(v4)
middle:
 v5=call @next(v3)
 jump forward(v5)
right:
 v6=call @next(v3)
 jump forward(v6)
forward(v7:i64):
 jump dispatch(v7)
done:
 return v2
}",
    )
    .unwrap();
    let pools = Pools {
        caller_saved: &[9, 10, 11],
        callee_saved: &[],
        ..pools()
    };
    let allocators = [
        &AllocationTier::Bounded as &dyn RegisterAllocator,
        &crate::regalloc::CallSiteAllocator {
            base: AllocationTier::Bounded,
        },
    ];
    for allocator in allocators {
        let selection = Selection::default();
        let input = AllocationInput {
            func: &module.functions[0],
            selection: &selection,
            pools: &pools,
            is_call: &|d| matches!(d, InstData::Call { .. }),
            returns_twice: &|_| false,
        };
        let baseline = allocator.allocate(&input);
        assert!(matches!(baseline.locs[0][2], Some(Loc::Stack(_))));
        assert!(matches!(baseline.locs[0][7], Some(Loc::Reg(_))));

        let mut selection = Selection::default();
        selection.dispatch_spill_optimizations = true;
        let input = AllocationInput {
            selection: &selection,
            ..input
        };
        let allocation = allocator.allocate(&input);
        assert!(matches!(allocation.locs[0][2], Some(Loc::Stack(_))));
        assert_eq!(allocation.locs[0][7], allocation.locs[0][2]);
        allocation.validate(&input).unwrap();
        for seed in 0..32 {
            transfer_tests::check_with_clobbers(&input, &allocation, seed, |inst, clobber| {
                if (input.is_call)(input.func.inst_data(inst)) {
                    for &reg in pools.caller_saved {
                        clobber(Loc::Reg(reg));
                    }
                }
            });
        }
    }
}

#[test]
fn division_remainder_and_aggregate_va_arg_act_as_region_barriers() {
    // A division_remainders root consumes RDX left by the preceding division;
    // region repair must never attach `before` transfers to it.
    let module = keel_ir::parse(
        "func @f(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64):
 v3 = sdiv v0, v1
 v4 = imul v3, v1
 v5 = isub v0, v4
 v6 = iadd v5, v2
 v7 = iadd v6, v2
 v8 = iadd v7, v2
 return v8
}",
    )
    .unwrap();
    let func = &module.functions[0];
    let block = func.entry_block().unwrap();
    let insts = func.block_insts(block);
    let mut selection = Selection::compute(func, crate::select::Target::X86);
    assert!(selection.division_remainders.contains_key(&insts[2]));
    selection.default_gpr_effect = (1 << 0) | (1 << 1) | (1 << 2);
    selection.declare_gpr_effect(insts[0], (1 << 0) | (1 << 2));
    selection.declare_gpr_effect(insts[2], 1 << 2);
    let pools = Pools {
        caller_saved: &[2, 6, 7],
        callee_saved: &[],
        float_caller_saved: &[],
        float_callee_saved: &[],
    };
    let input = AllocationInput {
        func,
        pools: &pools,
        selection: &selection,
        is_call: &|_| false,
        returns_twice: &|_| false,
    };
    let all_spilled = |input: &AllocationInput<'_>| {
        let f = input.func;
        let cfg = ControlFlowGraph::compute(f);
        let order = cfg.reverse_postorder(f);
        let intervals = build_intervals(
            f,
            &cfg,
            &order,
            input.is_call,
            input.returns_twice,
            input.selection,
        );
        let mut locs = [vec![None; f.num_values()], vec![None; f.num_values()]];
        let mut slots = 0;
        for interval in &intervals {
            locs[interval.half][interval.value.index()] = Some(Loc::Stack(slots));
            slots += interval.spill_units;
        }
        (
            baseline_allocation(order, locs, slots, input.pools),
            intervals,
        )
    };
    let (baseline, intervals) = all_spilled(&input);
    let repaired = super::repair_free(&input, baseline, &intervals);
    assert!(
        repaired.edits.instruction_index(insts[2]).is_none(),
        "division_remainders root must not receive region edits"
    );
    repaired.validate(&input).unwrap();

    // AggregateVaArg must also break regions rather than spanning or editing it.
    let va_module = keel_ir::parse(
        "func @g(ptr, i64) -> i64 {
 ss0 = stack_slot 24, align 8
block0(v0: ptr, v1: i64):
 v2 = iadd v1, v1
 v3 = va_arg_aggregate { i64, i64, i64 }, v0, ss0
 v4 = iadd v2, v1
 v5 = iadd v4, v1
 return v5
}",
    )
    .unwrap();
    let func = &va_module.functions[0];
    let block = func.entry_block().unwrap();
    let va_inst = func.block_insts(block)[1];
    let selection = Selection::default();
    let input = AllocationInput {
        func,
        pools: &pools,
        selection: &selection,
        is_call: &|_| false,
        returns_twice: &|_| false,
    };
    let (baseline, intervals) = all_spilled(&input);
    let repaired = super::repair_free(&input, baseline, &intervals);
    assert!(
        repaired.edits.instruction_index(va_inst).is_none(),
        "AggregateVaArg must be a region barrier"
    );
    repaired.validate(&input).unwrap();
}
