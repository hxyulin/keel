mod support;

use keel_ir::{BinaryOp as B, Block, Function, InsertPoint, InstData as D, Type, Value};
use keel_ir_interp::Interpreter;
use keel_opt::VectorTarget;
use std::collections::HashMap;

fn kernel(ty: Type) -> String {
    let extend = if ty == Type::I32 {
        "v8 = uext.i64 v5"
    } else {
        "v8 = iconst.i64 0"
    };
    let index = if ty == Type::I32 { "v8" } else { "v5" };
    let bytes = ty.bytes().unwrap();
    format!(
        "func @hot(ptr,{ty},{ty},{ty}) -> {ty} cc(c) {{
block0(v0: ptr,v1: {ty},v2: {ty},v3: {ty}):
 v4 = iconst.{ty} 0
 jump block1(v4,v3)
block1(v5: {ty},v6: {ty}):
 v7 = icmp.ult v5,v1
 brif v7,block2,block3
block2:
 {extend}
 v9 = iconst.i64 {bytes}
 v10 = imul {index},v9
 v11 = ptradd v0,v10
 v12 = load.{ty} v11
 v13 = xor v12,v2
 v14 = iconst.{ty} 1
 v15 = iadd v5,v14
 v17 = imul v13,v15
 v18 = iadd v6,v17
 jump block1(v15,v18)
block3:
 return v6
}}"
    )
}
fn optimize(src: &str, passes: &[&str]) -> keel_ir::Module {
    let mut m = keel_ir::parse(src).unwrap();
    keel_ir::verify_module(&m).unwrap();
    keel_opt::run_passes(&mut m, passes).unwrap();
    keel_ir::verify_module(&keel_ir::parse(&m.to_string()).unwrap()).unwrap();
    m
}
fn loads(f: &Function) -> usize {
    f.layout_insts()
        .filter(|(_, i)| matches!(f.inst_data(*i), D::Load { .. }))
        .count()
}
fn mask(ty: Type) -> u64 {
    if ty == Type::Ptr {
        u64::MAX
    } else {
        u64::MAX >> (64 - ty.bytes().unwrap() * 8)
    }
}

/// Runs `f` on the reference interpreter with `memory` (address to a
/// little-endian value, at most 8 bytes apart) mapped at its addresses
/// relative to the pointer inputs. Returns the result and the addresses of the
/// executed loads, so callers can compare trip counts and load order.
/// `resume` starts at a loop header with the given parameters instead.
fn execute(
    f: &Function,
    inputs: &[u64],
    memory: &HashMap<u64, u64>,
    resume: Option<(Block, Vec<u64>)>,
) -> (u64, Vec<u64>) {
    let resumed;
    let f = match resume {
        Some((header, args)) => {
            resumed = resume_at(f, header, &args);
            &resumed
        }
        None => f,
    };
    let mut interp = Interpreter::for_function(f).with_load_trace();
    let mut addrs: Vec<u64> = memory.keys().copied().collect();
    addrs.sort_unstable();
    let mut offset = 0;
    if let (Some(&low), Some(&high)) = (addrs.first(), addrs.last()) {
        // In address order, so each value keeps the bytes up to the next one.
        let mut bytes = vec![0; (high - low + 8) as usize];
        for addr in addrs {
            let at = (addr - low) as usize;
            bytes[at..at + 8].copy_from_slice(&memory[&addr].to_le_bytes());
        }
        offset = interp.memory_mut().alloc_bytes(&bytes, 8).wrapping_sub(low);
    }
    let entry = f.block_params(f.entry_block().unwrap());
    let inputs: Vec<u128> = inputs
        .iter()
        .zip(entry)
        .map(|(&x, &p)| match f.value_type(p) {
            Type::Ptr => u128::from(x.wrapping_add(offset)),
            _ => u128::from(x),
        })
        .collect();
    let result = support::first_result(interp.call(&f.name, &support::args(f, &inputs)), f);
    let trace = interp
        .load_trace()
        .iter()
        .map(|a| a.wrapping_sub(offset))
        .collect();
    (result as u64, trace)
}

/// A copy of `f` whose entry jumps to `header` with `args` as constants.
/// Equivalent to resuming at `header` because the entry only defines
/// constants and jumps there.
fn resume_at(f: &Function, header: Block, args: &[u64]) -> Function {
    let mut f = f.clone();
    let entry = f.entry_block().unwrap();
    let (&jump, body) = f.block_insts(entry).split_last().unwrap();
    assert!(
        body.iter()
            .all(|&i| matches!(f.inst_data(i), D::Iconst { .. }))
    );
    assert!(matches!(f.inst_data(jump), D::Jump { dest } if dest.block == header));
    let params = f.block_params(header).to_vec();
    let values: Vec<Value> = params
        .iter()
        .zip(args)
        .map(|(&p, &x)| {
            let ty = f.value_type(p);
            let inst = f.insert_inst(InsertPoint::Before(jump), D::Iconst { ty, imm: x as i64 });
            f.first_result(inst)
        })
        .collect();
    let D::Jump { dest } = f.inst_data_mut(jump) else {
        unreachable!()
    };
    dest.args = values;
    f
}

#[test]
fn actual_two_lane_shape_is_deterministic_idempotent_and_bounded() {
    for ty in [Type::I32, Type::I64] {
        let src = kernel(ty);
        let before = keel_ir::parse(&src).unwrap();
        let m = optimize(&src, &["loop-unroll"]);
        let f = &m.functions[0];
        assert_eq!(loads(f), 3, "original scalar plus two cloned loads");
        assert_eq!(f.num_blocks(), before.functions[0].num_blocks() + 3);
        assert!(f.layout_insts().count() - before.functions[0].layout_insts().count() <= 54);
        let pair_header = f.blocks().find(|&b| f.block_params(b).len() == 3).unwrap();
        let params = f.block_params(pair_header);
        let pair_body = match f.inst_data(*f.block_insts(pair_header).last().unwrap()) {
            D::Brif { dests, .. } => dests[0].block,
            _ => unreachable!(),
        };
        for lane in [params[1], params[2]] {
            assert!(f.block_insts(pair_body).iter().any(|&i|
                matches!(f.inst_data(i), D::Binary { op: B::Iadd, args } if args.contains(&lane))));
        }
        let text = m.to_string();
        assert_eq!(
            text,
            optimize(&src, &["loop-unroll", "loop-unroll"]).to_string()
        );
        assert_eq!(text, optimize(&src, &["loop-unroll"]).to_string());
        assert!(keel_opt::DEFAULT_PIPELINE.contains(&"loop-unroll"));
    }
}

#[test]
fn wrapping_seeds_trip_counts_exact_loads_and_iv_liveout() {
    for ty in [Type::I32, Type::I64] {
        for iv_liveout in [false, true] {
            let src = if iv_liveout {
                kernel(ty).replace("return v6", "return v5")
            } else {
                kernel(ty)
            };
            let before = keel_ir::parse(&src).unwrap();
            let after = optimize(&src, &["loop-unroll"]);
            let mut cleanup = after.clone();
            keel_opt::optimize(&mut cleanup).unwrap();
            for n in [0, 1, 2, 3, 4, 7, 16, 31, 64, 257] {
                let memory: HashMap<_, _> = (0..n)
                    .map(|i| {
                        (
                            0x1000 + i * u64::from(ty.bytes().unwrap()),
                            u64::MAX.wrapping_sub(i * 0x102030405),
                        )
                    })
                    .collect();
                for seed in [0, 1, u64::MAX, u64::MAX - 7, 0x8123456789abcdef] {
                    let k = seed.rotate_left(13) & mask(ty);
                    let input = [0x1000, n, k, seed];
                    let want = if iv_liveout {
                        n
                    } else {
                        (0..n).fold(seed & mask(ty), |s, i| {
                            let x =
                                memory[&(0x1000 + i * u64::from(ty.bytes().unwrap()))] & mask(ty);
                            s.wrapping_add((x ^ k).wrapping_mul(i + 1)) & mask(ty)
                        })
                    };
                    let expected = execute(&before.functions[0], &input, &memory, None);
                    assert_eq!(expected.0, want);
                    assert_eq!(
                        execute(&after.functions[0], &input, &memory, None),
                        expected
                    );
                    assert_eq!(
                        execute(&cleanup.functions[0], &input, &memory, None),
                        expected
                    );
                }
            }
        }
    }
}

#[test]
fn near_unsigned_maximum_pair_guard_and_tail_are_bounded() {
    // Resume at states satisfying the inductive iv<=bound invariant. This
    // checks MAX boundaries without executing billions of prefix iterations.
    for ty in [Type::I32, Type::I64] {
        let m = optimize(&kernel(ty), &["loop-unroll"]);
        let f = &m.functions[0];
        let h = f.blocks().find(|&b| f.block_params(b).len() == 3).unwrap();
        let max = mask(ty);
        for n in [0, 1, 2, 3] {
            let start = max - n;
            let bytes = u64::from(ty.bytes().unwrap());
            let memory: HashMap<_, _> = (start..max).map(|i| (i.wrapping_mul(bytes), 7)).collect();
            // Address base zero intentionally exercises modular pointer math.
            let got = execute(f, &[0, max, 0, 0], &memory, Some((h, vec![start, max, 5])));
            let want = (start..max).fold(4, |s: u64, i| {
                s.wrapping_add(7u64.wrapping_mul(i + 1)) & max
            });
            assert_eq!(got.0, want);
            assert_eq!(
                got.1,
                (start..max)
                    .map(|i| i.wrapping_mul(bytes))
                    .collect::<Vec<_>>()
            );
        }
    }
}

#[test]
fn unsupported_shapes_remain_byte_identical() {
    let src = kernel(Type::I64);
    let mut cases = vec![
        src.replace("iconst.i64 0\n jump", "iconst.i64 -2\n jump"),
        src.replace("iconst.i64 1\n v15", "iconst.i64 2\n v15"),
        src.replace("load.i64 v11", "load.i64 volatile v11"),
        src.replace("v17 = imul v13,v15", "v17 = imul v13,v6"),
        src.replace("v17 = imul v13,v15", "v17 = udiv v13,v15"),
        src.replace("v17 = imul v13,v15", "v17 = sdiv v13,v15"),
        src.replace("v17 = imul v13,v15", "v17 = srem v13,v15"),
        src.replace("v18 = iadd v6,v17", "v18 = imul v6,v17"),
        src.replace("v18 = iadd v6,v17", "v18 = iadd v6,v6"),
        src.replace(" v18 =", " store v13,v11\n v18 ="),
        format!("decl @effect()\n{}", src.replace(" v18 =", " call @effect()\n v18 =")),
        src.replace(" v18 =", " v50 = atomic_load.i64 relaxed v11\n v18 ="),
        src.replace(" jump block1(v15,v18)", " brif v7,block1(v15,v18),block3"),
        src.replace(" v18 =", " v50 = iconst.i64 0\n v51 = iconst.i64 0\n v52 = iconst.i64 0\n v53 = iconst.i64 0\n v54 = iconst.i64 0\n v55 = iconst.i64 0\n v56 = iconst.i64 0\n v57 = iconst.i64 0\n v58 = iconst.i64 0\n v59 = iconst.i64 0\n v18 ="),
    ];
    // Floating-point carried arithmetic is outside the reassociation contract.
    cases.push(
        src.replace(
            "func @hot(ptr,i64,i64,i64) -> i64",
            "func @hot(ptr,i64,f64,f64) -> f64",
        )
        .replace("v2: i64,v3: i64", "v2: f64,v3: f64")
        .replace("v6: i64", "v6: f64")
        .replace("load.i64", "load.f64")
        .replace("xor v12,v2", "fmul v12,v2")
        .replace("v17 = imul v13,v15", "v17 = fadd v13,v2")
        .replace("v18 = iadd", "v18 = fadd"),
    );
    for case in cases {
        let before = keel_ir::parse(&case).unwrap();
        keel_ir::verify_module(&before).unwrap();
        assert_eq!(
            before.to_string(),
            optimize(&case, &["loop-unroll"]).to_string(),
            "{case}"
        );
    }
}

#[test]
fn accepts_commuted_adds_and_frontend_unsigned_comparison() {
    let src = kernel(Type::I64)
        .replace("icmp.ult v5,v1", "icmp.ugt v1,v5")
        .replace("iadd v5,v14", "iadd v14,v5")
        .replace("iadd v6,v17", "iadd v17,v6");
    assert_eq!(loads(&optimize(&src, &["loop-unroll"]).functions[0]), 3);
}

#[test]
fn preserves_two_load_order_in_both_iterations_and_scalar_tail() {
    let src = kernel(Type::I64).replace(
        " v13 = xor v12,v2",
        " v40 = iconst.i64 8\n v41 = ptradd v11,v40\n v42 = load.i64 v41\n v13 = xor v12,v42",
    );
    let before = keel_ir::parse(&src).unwrap();
    let after = optimize(&src, &["loop-unroll"]);
    assert_eq!(loads(&after.functions[0]), 6);
    for n in [0, 1, 2, 3, 17] {
        let memory = (0..=n).map(|i| (0x1000 + i * 8, i * 13)).collect();
        let inputs = [0x1000, n, 1, u64::MAX];
        let expected = execute(&before.functions[0], &inputs, &memory, None);
        assert_eq!(
            execute(&after.functions[0], &inputs, &memory, None),
            expected
        );
        assert_eq!(
            expected.1,
            (0..n)
                .flat_map(|i| [0x1000 + i * 8, 0x1008 + i * 8])
                .collect::<Vec<_>>()
        );
    }
}

#[test]
fn mixed_induction_and_reduction_widths() {
    for (iv, sum) in [(Type::I32, Type::I64), (Type::I64, Type::I32)] {
        let src = kernel(iv)
            .replace(
                &format!("func @hot(ptr,{iv},{iv},{iv}) -> {iv}"),
                &format!("func @hot(ptr,{iv},{sum},{sum}) -> {sum}"),
            )
            .replace(
                &format!("v2: {iv},v3: {iv}"),
                &format!("v2: {sum},v3: {sum}"),
            )
            .replace(&format!("v6: {iv}"), &format!("v6: {sum}"))
            .replace(&format!("load.{iv}"), &format!("load.{sum}"))
            .replace(
                " v17 = imul v13,v15",
                &format!(
                    " v16 = {}.{sum} v15\n v17 = imul v13,v16",
                    if sum == Type::I64 { "uext" } else { "trunc" }
                ),
            );
        let before = keel_ir::parse(&src).unwrap();
        let after = optimize(&src, &["loop-unroll"]);
        assert_eq!(loads(&after.functions[0]), 3);
        for n in [0, 1, 2, 3, 17] {
            // Address scale remains that of the original induction-width kernel.
            let memory = (0..n)
                .map(|i| (0x1000 + i * u64::from(iv.bytes().unwrap()), u64::MAX - i))
                .collect();
            let inputs = [0x1000, n, 0x123456789, u64::MAX];
            assert_eq!(
                execute(&after.functions[0], &inputs, &memory, None),
                execute(&before.functions[0], &inputs, &memory, None)
            );
        }
    }
}

#[test]
fn skips_debug_functions_and_does_not_grow_after_default_cleanup() {
    let src = kernel(Type::I64);
    let mut debug = keel_ir::parse(&src).unwrap();
    debug.functions[0].debug_scopes.push(None);
    let before = debug.to_string();
    keel_opt::run_passes(&mut debug, &["loop-unroll"]).unwrap();
    assert_eq!(before, debug.to_string());
    let mut m = optimize(&src, &["loop-unroll"]);
    keel_opt::optimize(&mut m).unwrap();
    let before = m.to_string();
    keel_opt::run_passes(&mut m, &["loop-unroll"]).unwrap();
    assert_eq!(before, m.to_string());
}

#[test]
fn accepts_nested_loop_and_rejects_excess_live_values() {
    let nested = kernel(Type::I64)
        .replace(
            "block0(v0: ptr,v1: i64,v2: i64,v3: i64):",
            "block4(v0: ptr,v1: i64,v2: i64,v3: i64):\n jump block0\nblock0:",
        )
        .replace(" return v6", " jump block0");
    let params = (20..34).map(|v| format!(",v{v}: i64")).collect::<String>();
    let types = ",i64".repeat(14);
    let chain = (20..34)
        .map(|v| {
            format!(
                " v{} = iadd {},v{v}\n",
                v + 20,
                if v == 20 {
                    "v12".to_owned()
                } else {
                    format!("v{}", v + 19)
                }
            )
        })
        .collect::<String>();
    let pressure = format!(
        "func @pressure(ptr,i64,i64{types}) -> i64 {{
block0(v0: ptr,v1: i64,v2: i64{params}):
 v3 = iconst.i64 0
 jump block1(v3,v2)
block1(v5: i64,v6: i64):
 v7 = icmp.ult v5,v1
 brif v7,block2,block3
block2:
 v12 = load.i64 v0
 v14 = iconst.i64 1
 v15 = iadd v5,v14
{chain} v18 = iadd v6,v53
 jump block1(v15,v18)
block3:
 return v6
}}"
    );
    assert_eq!(loads(&optimize(&nested, &["loop-unroll"]).functions[0]), 3);
    {
        let src = pressure;
        let before = keel_ir::parse(&src).unwrap();
        keel_ir::verify_module(&before).unwrap();
        assert_eq!(
            before.to_string(),
            optimize(&src, &["loop-unroll"]).to_string()
        );
    }
}

#[test]
fn in_memory_aliased_body_results_do_not_resurrect_dead_computations() {
    for alias_to_load in [false, true] {
        let mut m = keel_ir::parse(&kernel(Type::I64)).unwrap();
        let f = &mut m.functions[0];
        let xor = f
            .layout_insts()
            .find_map(|(_, i)| matches!(f.inst_data(i), D::Binary { op: B::Xor, .. }).then_some(i))
            .unwrap();
        let original = f.first_result(xor);
        let target = if alias_to_load {
            let load = f
                .layout_insts()
                .find_map(|(_, i)| matches!(f.inst_data(i), D::Load { .. }).then_some(i))
                .unwrap();
            f.first_result(load)
        } else {
            f.block_params(f.entry_block().unwrap())[2]
        };
        // Deliberately retain the original XOR in layout: a valid intermediate
        // alias state which printing/reparsing cannot preserve.
        f.replace_all_uses(original, target);
        keel_ir::verify(f).unwrap();
        let before = f.clone();
        let memory = HashMap::from([(0x1000, 1), (0x1008, 1)]);
        let inputs = [0x1000, 2, 3, 0];
        let expected = execute(&before, &inputs, &memory, None);
        let changed = keel_opt::find_pass("loop-unroll")
            .unwrap()
            .run(f, &Default::default());
        keel_ir::verify(f).unwrap();
        let actual = execute(f, &inputs, &memory, None);
        println!(
            "alias_to_load={alias_to_load}, expected={expected:?}, actual={actual:?}, changed={changed}"
        );
        assert_eq!(actual, expected);
        assert!(
            !changed,
            "aliased body result must be conservatively rejected"
        );
        assert_eq!(f.resolve(original), target);
        assert_eq!(f.layout_insts().count(), before.layout_insts().count());
    }
}

#[test]
fn in_memory_header_aliases_and_multiresult_body_are_rejected() {
    for which in 0..4 {
        let src = if which == 3 {
            kernel(Type::I64).replace(" v13 = xor", " v40,v41 = uadd_overflow v12,v2\n v13 = xor")
        } else {
            kernel(Type::I64)
        };
        let mut m = keel_ir::parse(&src).unwrap();
        let f = &mut m.functions[0];
        let entry = f.entry_block().unwrap();
        let header = f
            .blocks()
            .find(|&b| b != entry && f.block_params(b).len() == 2)
            .unwrap();
        let (original, target) = match which {
            0 => (f.block_params(header)[0], f.block_params(entry)[1]),
            1 => (f.block_params(header)[1], f.block_params(entry)[3]),
            2 => {
                let pre_jump = *f.block_insts(entry).last().unwrap();
                let zero = f.insert_inst(
                    keel_ir::InsertPoint::Before(pre_jump),
                    D::Iconst {
                        ty: Type::I8,
                        imm: 0,
                    },
                );
                (
                    f.first_result(f.block_insts(header)[0]),
                    f.first_result(zero),
                )
            }
            3 => {
                let i = f
                    .layout_insts()
                    .find_map(|(_, i)| matches!(f.inst_data(i), D::Overflow { .. }).then_some(i))
                    .unwrap();
                (f.first_result(i), f.block_params(entry)[2])
            }
            _ => unreachable!(),
        };
        f.replace_all_uses(original, target);
        keel_ir::verify(f).unwrap();
        let count = f.layout_insts().count();
        assert!(
            !keel_opt::find_pass("loop-unroll")
                .unwrap()
                .run(f, &Default::default()),
            "case {which}"
        );
        keel_ir::verify(f).unwrap();
        assert_eq!(f.resolve(original), target);
        assert_eq!(f.layout_insts().count(), count);
    }
}

#[test]
fn signed_empty_bounds_tails_and_strength_reduction_order() {
    for ty in [Type::I32, Type::I64] {
        for commuted in [false, true] {
            let cmp = if commuted {
                "icmp.sgt v1,v5"
            } else {
                "icmp.slt v5,v1"
            };
            let src = kernel(ty).replace("icmp.ult v5,v1", cmp);
            let before = keel_ir::parse(&src).unwrap();
            for passes in [
                vec!["loop-unroll"],
                vec!["loop-strength-reduce", "canonicalize", "dce", "loop-unroll"],
            ] {
                let after = optimize(&src, &passes);
                assert_eq!(loads(&after.functions[0]), 3);
                for bound in [i64::MIN, -3, -1, 0, 1, 2, 3, 4, 7, 16, 31] {
                    let n = bound as u64 & mask(ty);
                    let signed = ((n << (64 - ty.bytes().unwrap() * 8)) as i64)
                        >> (64 - ty.bytes().unwrap() * 8);
                    let count = signed.max(0) as u64;
                    let memory = (0..count)
                        .map(|i| (0x1000 + i * u64::from(ty.bytes().unwrap()), u64::MAX - i))
                        .collect();
                    let input = [0x1000, n, 0x12345678, u64::MAX - 3];
                    assert_eq!(
                        execute(&after.functions[0], &input, &memory, None),
                        execute(&before.functions[0], &input, &memory, None)
                    );
                }
            }
        }
    }
}
#[test]
fn signed_maximum_pair_tail_does_not_wrap_iv() {
    for ty in [Type::I32, Type::I64] {
        let m = optimize(
            &kernel(ty).replace("icmp.ult", "icmp.slt"),
            &["loop-unroll"],
        );
        let f = &m.functions[0];
        let h = f.blocks().find(|&b| f.block_params(b).len() == 3).unwrap();
        let max = mask(ty) >> 1;
        for tail in 0..4 {
            let start = max - tail;
            let bytes = u64::from(ty.bytes().unwrap());
            let memory = (start..max).map(|i| (i.wrapping_mul(bytes), 7)).collect();
            let got = execute(
                f,
                &[0, max, 0, 0],
                &memory,
                Some((h, vec![start, mask(ty), 5])),
            );
            let want = (start..max).fold(4, |s: u64, i| {
                s.wrapping_add(7u64.wrapping_mul(i + 1)) & mask(ty)
            });
            assert_eq!(got.0, want);
            assert_eq!(
                got.1,
                (start..max)
                    .map(|i| i.wrapping_mul(bytes))
                    .collect::<Vec<_>>()
            );
        }
    }
}

#[test]
fn extra_same_width_recurrence_wraps_and_rejects_dependent_stride() {
    for ty in [Type::I32, Type::I64] {
        let src = kernel(ty)
            .replace(
                " jump block1(v4,v3)",
                &format!(" v41 = iconst.{ty} 7\n jump block1(v4,v3,v2)"),
            )
            .replace(
                &format!("block1(v5: {ty},v6: {ty})"),
                &format!("block1(v5: {ty},v6: {ty},v40: {ty})"),
            )
            .replace("xor v12,v2", "xor v12,v40")
            .replace(
                " jump block1(v15,v18)",
                " v42 = iadd v40,v41\n jump block1(v15,v18,v42)",
            );
        for liveout in [false, true] {
            let src = if liveout {
                src.replace("return v6", "return v40")
            } else {
                src.clone()
            };
            let before = keel_ir::parse(&src).unwrap();
            let after = optimize(&src, &["loop-unroll"]);
            assert_eq!(loads(&after.functions[0]), 3);
            for n in 0..18 {
                let memory = (0..n)
                    .map(|i| (0x1000 + i * u64::from(ty.bytes().unwrap()), i * 13))
                    .collect();
                let inputs = [0x1000, n, mask(ty) - 3, mask(ty) - 1];
                assert_eq!(
                    execute(&after.functions[0], &inputs, &memory, None),
                    execute(&before.functions[0], &inputs, &memory, None)
                );
            }
        }
        for unsupported in [
            src.replace("iadd v40,v41", "iadd v40,v5"),
            src.replace("iadd v40,v41", "iadd v40,v6"),
        ] {
            let before = keel_ir::parse(&unsupported).unwrap();
            assert_eq!(
                optimize(&unsupported, &["loop-unroll"]).to_string(),
                before.to_string()
            );
        }
    }
}

#[test]
fn calls_and_locations_outside_the_loop_do_not_block_unrolling() {
    let src = kernel(Type::I64);
    let outside = [
        format!(
            "decl @effect()\n{}",
            src.replace(
                " jump block1(v4,v3)",
                " call @effect()\n jump block1(v4,v3)"
            )
            .replace(" return v6", " call @effect()\n return v6")
        ),
        format!(
            "file f0 = \"t.c\"\n{}",
            src.replace(" return v6", " return v6 !f0:2:1")
        ),
    ];
    for case in &outside {
        assert_eq!(
            loads(&optimize(case, &["loop-unroll"]).functions[0]),
            3,
            "{case}"
        );
    }
    // Cloning would drop a location inside the loop.
    let inside = format!(
        "file f0 = \"t.c\"\n{}",
        src.replace(" v13 = xor v12,v2", " v13 = xor v12,v2 !f0:1:1")
    );
    let before = keel_ir::parse(&inside).unwrap().to_string();
    assert_eq!(before, optimize(&inside, &["loop-unroll"]).to_string());
}

#[path = "loop_unroll/exact.rs"]
mod exact;

#[test]
fn affine_parity_streams_preserve_seeds_wrapping_and_load_order() {
    for ty in [Type::I32, Type::I64] {
        let minimum = if ty == Type::I32 {
            i32::MIN as i64
        } else {
            i64::MIN
        };
        for coefficient in [0, 1, -1, 2, 31, minimum] {
            let source = kernel(ty).replace(
                "v18 = iadd v6,v17",
                &format!(
                    "v31 = iconst.{ty} {coefficient}\n v32 = imul v6,v31\n v18 = iadd v32,v17"
                ),
            );
            let before = keel_ir::parse(&source).unwrap();
            let after = optimize(&source, &["loop-unroll"]);
            assert_eq!(loads(&after.functions[0]), 3, "{after}");
            for n in [0, 1, 2, 3, 7, 8, 17] {
                let memory: HashMap<_, _> = (0..n)
                    .map(|i| {
                        (
                            4096 + i * ty.bytes().unwrap() as u64,
                            (i.wrapping_mul(1234567) ^ u64::MAX) & mask(ty),
                        )
                    })
                    .collect();
                for seed in [0, 1, 127, u64::MAX] {
                    let args = [4096, n, 131, seed];
                    let original = execute(&before.functions[0], &args, &memory, None);
                    let result = execute(&after.functions[0], &args, &memory, None);
                    let expected = (0..n).fold(seed, |s, i| {
                        s.wrapping_mul(coefficient as u64).wrapping_add(
                            (memory[&(4096 + i * ty.bytes().unwrap() as u64)] ^ 131)
                                .wrapping_mul(i + 1),
                        )
                    }) & mask(ty);
                    assert_eq!(
                        result.0, expected,
                        "{ty}, k={coefficient}, seed={seed}, n={n}"
                    );
                    assert_eq!(
                        result, original,
                        "{ty}, k={coefficient}, seed={seed}, n={n}"
                    );
                }
            }
            let mut again = after.clone();
            keel_opt::run_passes(&mut again, &["loop-unroll"]).unwrap();
            assert_eq!(again.to_string(), after.to_string());
        }
    }
}

#[test]
fn affine_streams_reject_nonconstant_coefficients_and_coupled_terms() {
    for source in [
        kernel(Type::I64).replace("v18 = iadd v6,v17", "v32 = imul v6,v2\n v18 = iadd v32,v17"),
        kernel(Type::I64).replace(
            "v18 = iadd v6,v17",
            "v31 = iconst.i64 31\n v32 = imul v6,v31\n v33 = xor v17,v6\n v18 = iadd v32,v33",
        ),
    ] {
        let after = optimize(&source, &["loop-unroll"]);
        assert_eq!(loads(&after.functions[0]), 1, "{after}");
    }
}
#[path = "loop_unroll/jam.rs"]
mod jam;

#[test]
fn strided_stores_keep_the_last_increment_and_empty_ranges_scalar() {
    use keel_ir_interp::Val;
    let source = "func @stride(ptr, i64, i64, i64, i8) -> i64 {
block0(v0: ptr, v1: i64, v2: i64, v3: i64, v4: i8):
 brif v4, block1(v1), block4
block1(v5: i64):
 v6 = icmp.ult v5, v2
 brif v6, block2, block3
block2:
 v7 = ptradd v0, v5
 v8 = iconst.i8 0
 store trap_ub v8, v7
 v9 = iadd v3, v5
 jump block1(v9)
block3:
 return v5
block4:
 return v1
}";
    let before = optimize(source, &[]);
    let after = optimize(source, &["loop-unroll"]);
    assert_eq!(after.to_string().matches("store ").count(), 5, "{after}");
    for (start, end, step, enter) in [
        (8, 5, 0, 1),
        (0, 8, 0, 0),
        (0, 8, 0, 1),
        (1, 13, 3, 1),
        (1, 14, 3, 1),
        (2, 60, 5, 1),
        (5, 8, u64::MAX - 1, 1),
    ] {
        let run = |module| {
            let mut interp = Interpreter::new(module).with_step_limit(256);
            let base = interp.memory_mut().alloc_bytes(&[0xff; 64], 8);
            let outcome = interp.call(
                "stride",
                &[
                    Val::Ptr(base),
                    Val::I64(start),
                    Val::I64(end),
                    Val::I64(step),
                    Val::I8(enter),
                ],
            );
            (outcome, interp.memory().read(base, 64).unwrap().to_vec())
        };
        assert_eq!(run(&before), run(&after));
    }
    for reject in [
        source.replace("icmp.ult", "icmp.slt"),
        source.replace(" trap_ub", " volatile"),
    ] {
        assert!(
            !optimize(&reject, &["loop-unroll"])
                .to_string()
                .contains("udiv")
        );
    }
}

fn strided_product() -> String {
    kernel(Type::I64)
        .replace("iconst.i64 8", "iconst.i64 4")
        .replace("imul v5,v9", "shl v5,v9")
        .replace("imul v13,v15", "umulhi v13,v15")
}

fn unroll_for(src: &str, target: VectorTarget) -> keel_ir::Module {
    let mut m = keel_ir::parse(src).unwrap();
    keel_ir::verify_module(&m).unwrap();
    keel_opt::run_passes_for_target(&mut m, &["loop-unroll"], target).unwrap();
    keel_ir::verify_module(&m).unwrap();
    m
}

#[test]
fn reverse_pairs_keep_independent_starts_and_load_order() {
    let src = "func @zip(ptr,ptr,i64,i64,i64,i64) -> i64 {
block0(v0:ptr,v1:ptr,v2:i64,v3:i64,v4:i64,v5:i64):
 v6 = iconst.i64 0
 jump block1(v6,v5)
block1(v7:i64,v8:i64):
 v9 = icmp.ult v7,v2
 brif v9,block2,block3
block2:
 v10 = iconst.i64 3
 v11 = isub v3,v7
 v12 = shl v11,v10
 v13 = ptradd v0,v12
 v14 = load.i64 v13
 v15 = isub v4,v7
 v16 = shl v15,v10
 v17 = ptradd v1,v16
 v18 = load.i64 v17
 v19 = imul v14,v18
 v20 = iadd v8,v19
 v21 = iconst.i64 1
 v22 = iadd v7,v21
 jump block1(v22,v20)
block3:
 return v8
}";
    let memory = (0..40u64)
        .map(|i| (0x1000 + i * 8, i.wrapping_mul(0x967ae08adf613c37)))
        .collect();
    for source in [
        src.to_string(),
        src.replace(" v11 = isub v3,v7\n", "")
            .replace("shl v11", "shl v7")
            .replace("icmp.ult", "icmp.slt"),
    ] {
        let original = keel_ir::parse(&source).unwrap();
        let changed = unroll_for(&source, VectorTarget::Aarch64Neon);
        assert_eq!(loads(&changed.functions[0]), 10);
        for n in [0, 1, 3, 4, 5, 7, 8, 17]
            .into_iter()
            .chain(source.contains("icmp.slt").then_some(u64::MAX))
        {
            let inputs = [0x1000, 0x10a0, n, 16, 19, u64::MAX - 37];
            assert_eq!(
                execute(&original.functions[0], &inputs, &memory, None),
                execute(&changed.functions[0], &inputs, &memory, None),
                "n={n}"
            );
        }
    }
    assert_eq!(
        loads(&unroll_for(src, VectorTarget::X86Sse2).functions[0]),
        6
    );
    // The starting index of either reverse stream must be invariant.
    let dependent = src.replace("isub v4,v7", "isub v14,v7");
    assert_eq!(
        loads(&unroll_for(&dependent, VectorTarget::Aarch64Neon).functions[0]),
        6
    );
}

fn check_strided(src: &str, words: usize) {
    let original = keel_ir::parse(src).unwrap();
    let changed = unroll_for(src, VectorTarget::Aarch64Neon);
    assert_eq!(loads(&changed.functions[0]), 5 * words);
    let memory = (0..34u64)
        .map(|i| (0x1000 + i * 8, i.wrapping_mul(0x967ae08adf613c37)))
        .collect();
    for n in (0..=9)
        .chain([15, 16, 17])
        .chain(src.contains("icmp.slt").then_some(u64::MAX))
    {
        let args = [0x1000, n, 0x91cdc7ea12044173, u64::MAX - 17];
        // Compare the result and every load address, including the scalar tail.
        assert_eq!(
            execute(&original.functions[0], &args, &memory, None),
            execute(&changed.functions[0], &args, &memory, None),
            "n={n}"
        );
    }
}

#[test]
fn strided_high_products_preserve_load_order_and_tail() {
    let src = strided_product();
    check_strided(&src, 1);
    check_strided(
        &src.replace("icmp.ult", "icmp.slt")
            .replace("umulhi", "smulhi"),
        1,
    );
    let pair = src
        .replace(
            "v13 = xor v12,v2",
            "v19 = iconst.i64 8
 v20 = ptradd v11,v19
 v13 = load.i64 v20",
        )
        .replace("umulhi v13,v15", "umulhi v12,v13");
    check_strided(&pair, 2);
    let other_row = pair.replace("v19 = iconst.i64 8", "v19 = iconst.i64 16");
    assert_eq!(
        loads(&unroll_for(&other_row, VectorTarget::Aarch64Neon).functions[0]),
        2
    );
}

#[test]
fn strided_checked_product_discounts_one_address() {
    // Twenty instructions plus the backedge. The high word must equal the
    // sign extension of the low word for the product to fit.
    let src = strided_product().replace(
        "v17 = umulhi v13,v15",
        "v19 = sext.i128 v13
 v20 = iconst.i128 -37
 v21 = imul v19,v20
 v22 = trunc.i64 v21
 v23 = iconst.i32 64
 v24 = sshr v21,v23
 v25 = trunc.i64 v24
 v26 = iconst.i32 63
 v27 = sshr v22,v26
 v28 = icmp.eq v25,v27
 v17 = select v28,v22,v8",
    );
    check_strided(&src, 1);
    let too_large = src.replace(
        "v18 = iadd v6,v17",
        "v29 = xor v17,v2
 v18 = iadd v6,v29",
    );
    assert_eq!(
        loads(&unroll_for(&too_large, VectorTarget::Aarch64Neon).functions[0]),
        1
    );
}

#[test]
fn strided_products_require_an_aarch64_stream() {
    let src = strided_product();
    assert_eq!(loads(&optimize(&src, &["loop-unroll"]).functions[0]), 1);
    assert_eq!(
        loads(&unroll_for(&src, VectorTarget::X86Sse2).functions[0]),
        1
    );
    for rejected in [
        src.replace("load.i64 v11", "load.i64 volatile v11"),
        src.replace("shl v5,v9", "shl v5,v5"),
        src.replace("iconst.i64 4", "iconst.i64 3"),
        src.replace("iconst.i64 4", "iconst.i64 9"),
    ] {
        assert_eq!(
            loads(&unroll_for(&rejected, VectorTarget::Aarch64Neon).functions[0]),
            1
        );
    }
}

#[test]
fn strided_saturation_exposes_only_the_loop_choice() {
    let src = "func @hot(ptr,i64,i64,i64) -> i64 cc(c) {
block0(v0:ptr,v1:i64,v2:i64,v3:i64):
 v4 = iconst.i64 0
 jump block1(v4,v3)
block1(v5:i64,v6:i64):
 v7 = icmp.ult v5,v1
 brif v7,block2,block5
block2:
 v8 = iconst.i64 4
 v9 = shl v5,v8
 v10 = ptradd v0,v9
 v11 = load.i64 v10
 v12 = imul v11,v2
 v13 = umulhi v11,v2
 brif v13,block3,block4(v12)
block3:
 v14 = iconst.i64 -1
 jump block4(v14)
block4(v15:i64):
 v16 = iadd v15,v6
 v17 = iconst.i64 1
 v18 = iadd v5,v17
 jump block1(v18,v16)
block5:
 brif v6,block6,block7(v2)
block6:
 v19 = iconst.i64 17
 jump block7(v19)
block7(v20:i64):
 v21 = xor v6,v20
 return v21
}";
    check_strided(src, 1);
    let count = |s: &str, target| {
        let m = unroll_for(s, target);
        m.functions[0]
            .layout_insts()
            .filter(|&(_, i)| matches!(m.functions[0].inst_data(i), D::Select { .. }))
            .count()
    };
    assert_eq!(count(src, VectorTarget::Aarch64Neon), 5);
    assert_eq!(count(src, VectorTarget::X86Sse2), 0);
    assert_eq!(
        count(
            &src.replace("v14 = iconst.i64 -1", "v14 = load.i64 volatile v0"),
            VectorTarget::Aarch64Neon
        ),
        0
    );
    assert_eq!(
        count(
            &src.replace("iconst.i64 4", "iconst.i64 3"),
            VectorTarget::Aarch64Neon
        ),
        0
    );
}

fn checked_product(signed: bool, factor: i64) -> String {
    let (ext, shift, select) = if signed {
        (
            "sext",
            "sshr",
            "v26 = iconst.i32 63
 v27 = sshr v22,v26
 v28 = icmp.eq v25,v27
 v17 = select v28,v22,v8",
        )
    } else {
        ("uext", "ushr", "v17 = select v25,v8,v22")
    };
    strided_product()
        .replace("v13 = xor v12,v2", &format!("v13 = iconst.i64 {factor}"))
        .replace(
            "v17 = umulhi v13,v15",
            &format!(
                "v19 = {ext}.i128 v12
 v20 = {ext}.i128 v13
 v21 = imul v19,v20
 v22 = trunc.i64 v21
 v23 = iconst.i32 64
 v24 = {shift} v21,v23
 v25 = trunc.i64 v24
 {select}"
            ),
        )
}

fn packed_pairs(m: &keel_ir::Module) -> usize {
    let f = &m.functions[0];
    f.layout_insts()
        .filter(|&(_, i)| matches!(f.inst_data(i),D::VectorShuffle{lanes,..} if lanes==&[0,2]))
        .count()
}

#[test]
fn checked_products_preserve_boundaries_seed_and_exact_reads() {
    for (signed, k) in [
        (false, 16),
        (false, 1000),
        (false, -2),
        (true, 10),
        (true, -37),
        (true, i64::MIN),
    ] {
        let mut src = checked_product(signed, k);
        if k < 0 {
            src = src
                .replace("imul v19,v20", "imul v20,v19")
                .replace("iadd v6,v17", "iadd v17,v6")
                .replace("icmp.eq v25,v27", "icmp.ne v27,v25")
                .replace("select v28,v22,v8", "select v28,v8,v22");
        }
        if k == 1000 {
            src = src
                .replace("select v25,v8,v22", "select v29,v22,v8")
                .replace("v17 = select", "v29 = icmp.eq v8,v25\n v17 = select")
                .replace("iconst.i64 4", "iconst.i64 8")
                .replace("icmp.ult", "icmp.slt");
        }
        let m = unroll_for(&src, VectorTarget::Aarch64Neon);
        assert_eq!(packed_pairs(&m), 2, "{src}");
        assert_eq!(loads(&m.functions[0]), 5);
        let (a, b) = if signed {
            ((i64::MIN / k) as u64, (i64::MAX / k) as u64)
        } else {
            (0, u64::MAX / k as u64)
        };
        let values = [
            a.wrapping_sub(1),
            a,
            a.wrapping_add(1),
            b.wrapping_sub(1),
            b,
            b.wrapping_add(1),
            1,
            u64::MAX,
            0,
            7,
            1 << 63,
            3,
        ];
        let stride = if k == 1000 { 256 } else { 16 };
        let mut memory = HashMap::new();
        let mut trace = Vec::new();
        let mut expected = u64::MAX - 17;
        for n in 0..=values.len() {
            if n > 0 {
                let addr = 0x1000 + (n as u64 - 1) * stride;
                let x = values[n - 1];
                memory.insert(addr, x);
                trace.push(addr);
                let term = if signed {
                    (x as i64).checked_mul(k).unwrap_or(0) as u64
                } else {
                    x.checked_mul(k as u64).unwrap_or(0)
                };
                expected = expected.wrapping_add(term);
            }
            let args = [0x1000, n as u64, 0, u64::MAX - 17];
            assert_eq!(
                execute(&m.functions[0], &args, &memory, None),
                (expected, trace.clone()),
                "signed={signed}, k={k}, n={n}"
            );
        }
        if k == 1000 {
            assert_eq!(
                execute(&m.functions[0], &[0x1000, u64::MAX, 0, 17], &memory, None),
                (17, vec![])
            );
        }
    }
}

#[test]
fn checked_packing_needs_the_exact_overflow_test_and_one_word() {
    let u = checked_product(false, 16);
    let s = checked_product(true, -37);
    assert_eq!(packed_pairs(&unroll_for(&u, VectorTarget::X86Sse2)), 0);
    for rejected in [
        u.replace("v8,v22", "v14,v22"),
        u.replace("v25,v8,v22", "v25,v22,v8"),
        u.replace("ushr v21", "ushr v19"),
        u.replace("iconst.i32 64", "iconst.i32 63"),
        u.replace("uext.i128 v12", "sext.i128 v12"),
        u.replace("uext.i128 v13", "uext.i128 v2"),
        u.replace("v13 = iconst", "v30 = load.i64 v11\n v13 = iconst"),
        u.replace("load.i64 v11", "load.i64 volatile v11"),
        s.replace("sshr v22", "sshr v12"),
        s.replace("icmp.eq", "icmp.ne"),
        checked_product(true, -1),
    ] {
        assert_eq!(
            packed_pairs(&unroll_for(&rejected, VectorTarget::Aarch64Neon)),
            0,
            "{rejected}"
        );
    }
}
