use super::{carried_hash, loads, optimize};
use keel_ir::{Function, InstData, Module, Type};
use keel_ir_interp::{Interpreter, Outcome, Val};

fn checked(source: &str) -> (Module, Module) {
    let before = keel_ir::parse(source).unwrap();
    let after = optimize(source);
    keel_ir::verify_module(&after).unwrap();
    (before, after)
}

fn i64_loads(f: &Function) -> usize {
    f.layout_insts()
        .filter(|&(_, inst)| matches!(f.inst_data(inst), InstData::Load { ty: Type::I64, .. }))
        .count()
}

#[test]
fn guarded_hash_only_reads_on_loop_entry() {
    let source = carried_hash()
        .replace(" v3=load.i64 v0\n", "")
        .replace("load.i64 v0", "load.i64 align 8 trap_ub v0")
        .replace("load.i8 v7", "load.i8 trap_ub v7")
        .replace(
            " v17=load.i64 align 8 trap_ub v0\n return v17",
            " return v2",
        );
    let (before, after) = checked(&source);
    assert_eq!(loads(&after), 2, "{after}");
    let fun = &after.functions[0];
    let header = fun.blocks().nth(1).unwrap();
    assert_eq!(fun.block_params(header).len(), 2);
    assert!(
        !fun.block_insts(header)
            .iter()
            .any(|&i| { matches!(fun.inst_data(i), InstData::Load { ty: Type::I64, .. }) })
    );
    assert!(after.to_string().contains("load.i64 align 8 trap_ub"));
    for n in [0, 1, 7, 31] {
        for offset in [0, 1, 7, 16] {
            let outcomes = [&before, &after].map(|m| {
                let mut interp = Interpreter::for_function(&m.functions[0]).with_load_trace();
                let bytes: Vec<_> = (0..64).map(|v| (v * 137 + 17) as u8).collect();
                let ptr = interp.memory_mut().alloc_bytes(&bytes, 8);
                let (hash, input) = if n == 0 { (0, 0) } else { (ptr, ptr + offset) };
                let Outcome::Return(values) =
                    interp.call("hash", &[Val::Ptr(hash), Val::Ptr(input), Val::I64(n)])
                else {
                    panic!("hash must return for length {n} and offset {offset}");
                };
                (
                    values,
                    interp.memory().read(ptr, 64).unwrap().to_vec(),
                    interp.load_trace().len(),
                )
            });
            assert_eq!(outcomes[0].0, outcomes[1].0);
            assert_eq!(outcomes[0].1, outcomes[1].1);
            assert_eq!(outcomes[1].2, (n + u64::from(n != 0)) as usize);
        }
    }
}

const MULTIPATH: &str = "func @f(ptr, i64, i8) {
entry(v0: ptr, v1: i64, v2: i8):
 v3 = iconst.i64 1
 brif v2, seeded, guard
seeded:
 v4 = load.i64 v0
 jump head(v1)
guard:
 brif v1, head(v1), exit
head(v5: i64):
 v6 = load.i64 v0
 v7 = iadd v6, v3
 brif v2, written, latch
written:
 store v7, v0
 jump latch
latch:
 v8 = isub v5, v3
 v9 = icmp.ugt v5, v3
 brif v9, head(v8), exit
exit:
 return
}";

#[test]
fn read_only_loop_preserves_only_reads_available_on_every_entry() {
    let source = "func @f(ptr, i64, i8) -> i64 {
entry(v0: ptr, v1: i64, v2: i8):
 v3 = iconst.i64 1
 v4 = load.i64 v0
 brif v2, head(v1), guard
guard:
 brif v1, head(v1), exit
head(v5: i64):
 v6 = load.i64 v0
 v7 = icmp.ugt v5, v3
 v10 = icmp.ne v6, v3
 v11 = and v7, v10
 brif v11, latch, exit
latch:
 v8 = isub v5, v3
 jump head(v8)
exit:
 v9 = load.i64 v0
 return v9
}";
    let (before, after) = checked(source);
    assert_eq!(loads(&after), 1, "{after}");
    for (n, mode) in [(0, 0), (1, 1), (7, 0), (7, 1)] {
        let results = [&before, &after].map(|m| {
            let mut interp = Interpreter::for_function(&m.functions[0]).with_load_trace();
            let ptr = interp.memory_mut().alloc_bytes(&17u64.to_le_bytes(), 8);
            let Outcome::Return(values) =
                interp.call("f", &[Val::Ptr(ptr), Val::I64(n), Val::I8(mode)])
            else {
                panic!("expected a return");
            };
            (values, interp.load_trace().len())
        });
        assert_eq!(results[0].0, results[1].0);
        assert_eq!(results[1].1, 1);
    }
    for blocked in [
        source
            .replace(" v4 = load.i64 v0\n", "")
            .replace("guard:", "guard:\n v4 = load.i64 v0"),
        source.replace("latch:", "latch:\n fence seq_cst"),
        source.replace("latch:", "latch:\n store v2, v0"),
        source.replace("v6 = load.i64 v0", "v6 = load.i64 align 8 v0"),
    ] {
        let (_, after) = checked(&blocked);
        let f = &after.functions[0];
        let head = f.blocks().nth(2).unwrap();
        assert!(
            f.block_insts(head)
                .iter()
                .any(|&i| matches!(f.inst_data(i), InstData::Load { .. })),
            "{after}"
        );
    }
}

#[test]
fn joins_seeded_and_unseeded_entries_and_written_and_unchanged_paths() {
    let (before, after) = checked(MULTIPATH);
    let fun = &after.functions[0];
    assert_eq!(i64_loads(fun), 2, "{after}");
    assert_eq!(fun.block_params(fun.blocks().nth(3).unwrap()).len(), 2);
    assert_eq!(fun.block_params(fun.blocks().nth(5).unwrap()).len(), 1);
    for n in [0, 1, 7] {
        for mode in [0, 1] {
            let observations = [&before, &after].map(|m| {
                let mut interp = Interpreter::for_function(&m.functions[0]).with_load_trace();
                let ptr = interp.memory_mut().alloc_bytes(&17u64.to_le_bytes(), 8);
                let outcome = interp.call("f", &[Val::Ptr(ptr), Val::I64(n), Val::I8(mode)]);
                assert!(matches!(outcome, Outcome::Return(_)), "{outcome:?}");
                (
                    interp.memory().read(ptr, 8).unwrap().to_vec(),
                    interp.load_trace().len(),
                )
            });
            assert_eq!(observations[0].0, observations[1].0);
            assert_eq!(observations[1].1, usize::from(n > 0 || mode == 1));
        }
    }
}

#[test]
fn conditional_read_stays_conditional_without_a_seed() {
    let source = MULTIPATH.replace(" v4 = load.i64 v0\n", "").replace(
        " v6 = load.i64 v0\n v7 = iadd v6, v3\n brif v2, written, latch\nwritten:\n",
        " brif v2, written, latch\nwritten:\n v6 = load.i64 notrap v0\n v7 = iadd v6, v3\n",
    );
    let (_, after) = checked(&source);
    let f = &after.functions[0];
    let written = f.blocks().nth(4).unwrap();
    assert_eq!(i64_loads(f), 1, "{after}");
    assert!(matches!(
        f.inst_data(f.block_insts(written)[0]),
        InstData::Load { .. }
    ));
    let outcome = Interpreter::for_function(f).call("f", &[Val::Ptr(0), Val::I64(7), Val::I8(0)]);
    assert!(matches!(outcome, Outcome::Return(_)), "{outcome:?}");
}

#[test]
fn register_neon_preserves_loop_values_but_still_blocks_speculative_entry_reads() {
    let source = "func @update(ptr, i64, i32x4) {
entry(v0: ptr, v1: i64, v2: i32x4):
 v3 = load.i32x4 v0
 jump head(v1)
head(v4: i64):
 v5 = neon_sqdmulh.i32x4(v2, v2)
 v6 = load.i32x4 v0
 v7 = vxor v6, v5
 store v7, v0
 v8 = iconst.i64 1
 v9 = isub v4, v8
 brif v9, head(v9), exit
exit:
 return
}";
    let (_, after) = checked(source);
    assert_eq!(loads(&after), 1, "{after}");
    assert!(after.to_string().contains("neon_sqdmulh"));
    for blocked in [
        source.replace(" v3 = load.i32x4 v0\n", ""),
        source.replace(" v6 = load", " neon_st1.i32x4(v0, v5)\n v6 = load"),
    ] {
        let (before, after) = checked(&blocked);
        assert_eq!(before.to_string(), after.to_string());
    }
}

#[test]
fn volatile_and_atomic_accumulator_reads_are_untouched() {
    for read in ["load.i64 volatile v0", "atomic_load.i64 relaxed v0"] {
        let source = MULTIPATH.replace("v6 = load.i64 v0", &format!("v6 = {read}"));
        let (before, after) = checked(&source);
        assert_eq!(before.to_string(), after.to_string(), "{read}");
    }
}

#[test]
fn disjoint_accumulators_are_carried_across_nested_iterations() {
    let source = "func @f(ptr, i64, i64) {
entry(v0: ptr, v1: i64, v2: i64):
 v3 = iconst.i64 1
 v4 = iconst.i64 8
 v5 = ptradd v0, v4
 jump outer(v1)
outer(v6: i64):
 v7 = load.i64 trap_ub v0
 v8 = iadd v7, v3
 store v8, v0
 brif v2, inner(v2), tail
inner(v9: i64):
 v10 = load.i64 v5
 v11 = iadd v10, v8
 store v11, v5
 v12 = isub v9, v3
 v13 = icmp.ugt v9, v3
 brif v13, inner(v12), tail
tail:
 v14 = isub v6, v3
 v15 = icmp.ugt v6, v3
 brif v15, outer(v14), exit
exit:
 return
}";
    let (before, after) = checked(source);
    let f = &after.functions[0];
    for block in f.blocks().skip(1).take(2) {
        assert_eq!(f.block_params(block).len(), 2, "{after}");
        assert!(
            !f.block_insts(block)
                .iter()
                .any(|&inst| matches!(f.inst_data(inst), InstData::Load { .. })),
            "{after}"
        );
    }
    for n in [1, 2, 4] {
        for m in [0, 1, 7] {
            let results = [&before, &after].map(|module| {
                let mut interp = Interpreter::for_function(&module.functions[0]);
                let ptr = interp.memory_mut().alloc_bytes(&[0; 16], 8);
                let outcome = interp.call("f", &[Val::Ptr(ptr), Val::I64(n), Val::I64(m)]);
                assert!(matches!(outcome, Outcome::Return(_)), "{outcome:?}");
                interp.memory().read(ptr, 16).unwrap().to_vec()
            });
            assert_eq!(results[0], results[1]);
        }
    }
}

#[test]
fn two_disjoint_fields_in_one_guarded_loop_share_an_entry_block() {
    let source = MULTIPATH
        .replace(
            " v3 = iconst.i64 1",
            " v3 = iconst.i64 1\n v10 = iconst.i64 8\n v11 = ptradd v0, v10",
        )
        .replace(
            " v6 = load.i64 v0",
            " v6 = load.i64 trap_ub v0\n v12 = load.i64 trap_ub v11",
        )
        .replace(
            " store v7, v0",
            " v13 = iadd v12, v7\n store v7, v0\n store v13, v11",
        );
    let (before, after) = checked(&source);
    assert_eq!(
        after.functions[0].num_blocks(),
        before.functions[0].num_blocks() + 1
    );
    assert_eq!(
        after.functions[0]
            .block_params(after.functions[0].blocks().nth(3).unwrap())
            .len(),
        3,
        "{after}"
    );
    assert_eq!(after.to_string().matches("store ").count(), 2);
}

#[test]
fn multi_block_loop_carries_the_store_from_its_latch() {
    let (_, after) = checked(
        "func @f(ptr, i64, i8) {
entry(v0: ptr, v1: i64, v2: i8):
 v3 = load.i64 v0
 jump head
head:
 v4 = load.i64 v0
 jump latch
latch:
 v5 = load.i64 v0
 v6 = iadd v4, v5
 store v6, v0
 brif v2, head, exit
exit:
 return
}",
    );
    assert_eq!(loads(&after), 1, "{after}");
}
