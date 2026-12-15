//! Promotion in a function with invokes. The pass gives no argument to an
//! invoke's own edges, so a field reaches a destination from the invoke's
//! block, through a split normal edge or from the dominator of a shared
//! landing pad, or stays in memory.
use super::{memory, optimize_with_pass};
use keel_ir::{Function, InstData as D};
use keel_ir_interp::{Interpreter, Outcome, Val};

const DECLS: &str = "\
decl @personality()
decl @sink(i64) nounwind
func @may(i64) -> i64 noinline {
block0(v0: i64):
 v1 = iconst.i64 3
 v2 = imul v0, v1
 return v2
}
";
const PASSES: [&str; 2] = ["stack-promote", "stack-promote-large"];

fn promoted(body: &str, pass: &str) -> keel_ir::Module {
    optimize_with_pass(&format!("{DECLS}{body}"), pass)
}

fn f(m: &keel_ir::Module) -> &Function {
    m.functions.iter().find(|f| f.name == "f").unwrap()
}

fn params(f: &Function) -> usize {
    f.blocks().map(|b| f.block_params(b).len()).sum()
}

fn result(m: &keel_ir::Module, args: &[i64]) -> u64 {
    let args: Vec<_> = args.iter().map(|&x| Val::I64(x as u64)).collect();
    match Interpreter::new(m).call("f", &args) {
        Outcome::Return(values) => values[0].as_u128().unwrap() as u64,
        other => panic!("{other:?}"),
    }
}

/// The values the landing pads pass to `@sink`, as IR text.
fn sunk(f: &Function) -> Vec<String> {
    f.layout_insts()
        .filter_map(|(_, i)| match f.inst_data(i) {
            D::Call { args, .. } => Some(f.resolve(args[0]).to_string()),
            _ => None,
        })
        .collect()
}

#[test]
fn a_field_reaches_the_only_destinations_of_an_invoke_without_parameters() {
    // The second invoke is in the normal destination of the first, which
    // already took the field from its predecessor. Each landing pad reads
    // the value of its own invoke: v1, then v1 + v3.
    let body = "func @f(i64, i64) -> i64 personality @personality {
 ss0 = stack_slot 8, align 8
block0(v0: i64, v1: i64):
 v2 = stack_addr ss0
 store v1, v2
 v3 = invoke @may(v0), block1, block3
block1:
 v4 = load.i64 v2
 v5 = iadd v4, v3
 store v5, v2
 v6 = invoke @may(v5), block2, block4
block2:
 v7 = load.i64 v2
 v8 = iadd v7, v6
 return v8
block3:
 v9, v10 = landingpad cleanup
 v11 = load.i64 v2
 call @sink(v11)
 trap
block4:
 v12, v13 = landingpad cleanup
 v14 = load.i64 v2
 call @sink(v14)
 trap
}";
    let before = keel_ir::parse(&format!("{DECLS}{body}")).unwrap();
    for pass in PASSES {
        let m = promoted(body, pass);
        let f = f(&m);
        assert_eq!((memory(f), params(f)), (0, 2), "{pass}");
        assert_eq!(f.num_blocks(), 5, "{pass}");
        assert_eq!(sunk(f), ["v1", "v5"], "{pass}");
        for args in [[0, 0], [5, 7], [-3, 1 << 40]] {
            assert_eq!(result(&m, &args), result(&before, &args), "{pass}");
        }
    }
}

#[test]
fn a_shared_normal_destination_takes_fields_through_one_split_edge() {
    // The loop header is the normal destination of the invoke that ends the
    // loop body, and the entry block also jumps to it. Both fields change in
    // the loop, so both arrive as parameters over the one new block.
    let body = "func @f(i64, i64) -> i64 personality @personality {
 ss0 = stack_slot 8, align 8
 ss1 = stack_slot 8, align 8
block0(v0: i64, v1: i64):
 v2 = stack_addr ss0
 v3 = stack_addr ss1
 v4 = iconst.i64 0
 store v4, v2
 store v1, v3
 jump block1
block1:
 v5 = load.i64 v2
 v6 = icmp.ult v5, v0
 brif v6, block2, block3
block2:
 v7 = load.i64 v3
 v8 = iadd v7, v5
 store v8, v3
 v9 = iconst.i64 1
 v10 = iadd v5, v9
 store v10, v2
 v11 = invoke @may(v8), block1, block4
block3:
 v12 = load.i64 v3
 return v12
block4:
 v13, v14 = landingpad cleanup
 v15 = load.i64 v3
 call @sink(v15)
 trap
}";
    let before = keel_ir::parse(&format!("{DECLS}{body}")).unwrap();
    for pass in PASSES {
        let m = promoted(body, pass);
        let f = f(&m);
        assert_eq!(memory(f), 0, "{pass}");
        assert_eq!(f.num_blocks(), 6, "{pass}");
        let header = f.blocks().nth(1).unwrap();
        assert_eq!(f.block_params(header).len(), 2, "{pass}");
        let invoke = f
            .layout_insts()
            .find(|&(_, i)| matches!(f.inst_data(i), D::Invoke { .. }))
            .unwrap()
            .1;
        let edge = f.inst_data(invoke).branch_dests()[0].block;
        let [jump] = f.block_insts(edge) else {
            panic!("{pass}: the split edge only jumps")
        };
        let [dest] = f.inst_data(*jump).branch_dests() else {
            panic!("{pass}")
        };
        assert_eq!((dest.block, dest.args.len()), (header, 2), "{pass}");
        // The pad reads the sum that the invoke's block stored.
        assert_eq!(sunk(f), ["v8"], "{pass}");
        for args in [[0, 9], [1, 9], [6, 2]] {
            assert_eq!(result(&m, &args), result(&before, &args), "{pass}");
        }
    }
}

#[test]
fn a_split_edge_takes_over_the_arguments_of_its_invoke() {
    // The invoke already passes its own result and v4 to the loop header,
    // and two values to its landing pad. The new block is the only place
    // after the invoke where the result is defined, so the result moves to
    // its jump with v4, and the field follows them. The landing pad keeps
    // its parameters and reads the field from the invoke's block.
    let body = "func @f(i64, i64) -> i64 personality @personality {
 ss0 = stack_slot 8, align 8
block0(v0: i64, v1: i64):
 v2 = stack_addr ss0
 v3 = iconst.i64 0
 store v3, v2
 jump block1(v1, v0)
block1(v4: i64, v5: i64):
 v6 = load.i64 v2
 v7 = icmp.ult v6, v0
 brif v7, block2, block3
block2:
 v8 = iconst.i64 1
 v9 = iadd v6, v8
 store v9, v2
 v10 = invoke @may(v4), block1(v10, v4), block4(v5, v4)
block3:
 v11 = isub v4, v5
 return v11
block4(v12: i64, v13: i64):
 v14, v15 = landingpad cleanup
 v16 = load.i64 v2
 call @sink(v16)
 call @sink(v12)
 trap
}";
    let before = keel_ir::parse(&format!("{DECLS}{body}")).unwrap();
    for pass in PASSES {
        let m = promoted(body, pass);
        let f = f(&m);
        assert_eq!(memory(f), 0, "{pass}");
        let header = f.blocks().nth(1).unwrap();
        assert_eq!(f.block_params(header).len(), 3, "{pass}");
        let invoke = f
            .layout_insts()
            .find(|&(_, i)| matches!(f.inst_data(i), D::Invoke { .. }))
            .unwrap()
            .1;
        let [normal, unwind] = f.inst_data(invoke).branch_dests() else {
            panic!("{pass}")
        };
        assert!(normal.args.is_empty(), "{pass}: {f}");
        let text = |values: &[keel_ir::Value]| -> Vec<_> {
            values.iter().map(|&v| f.resolve(v).to_string()).collect()
        };
        assert_eq!(text(&unwind.args), ["v5", "v4"], "{pass}");
        let [jump] = f.block_insts(normal.block) else {
            panic!("{pass}: the split edge only jumps")
        };
        let [dest] = f.inst_data(*jump).branch_dests() else {
            panic!("{pass}")
        };
        assert_eq!(dest.block, header, "{pass}");
        assert_eq!(text(&dest.args), ["v10", "v4", "v9"], "{pass}");
        assert_eq!(sunk(f), ["v9", "v12"], "{pass}");
        for args in [[0, 9], [1, 9], [5, 2]] {
            assert_eq!(result(&m, &args), result(&before, &args), "{pass}");
        }
    }
}

#[test]
fn a_shared_landing_pad_reads_the_value_that_every_invoke_carries() {
    // Nothing between block0 and the two invokes writes ss0, so block5 reads
    // the value that block0 stored. block2 and block3 pass it on as a
    // parameter, which the pad does not need.
    let body = "func @f(i64, i64) -> i64 personality @personality {
 ss0 = stack_slot 8, align 8
block0(v0: i64, v1: i64):
 v2 = stack_addr ss0
 store v1, v2
 v3 = invoke @may(v0), block1, block5
block1:
 v4 = icmp.ult v3, v1
 brif v4, block2, block3
block2:
 jump block3
block3:
 v5 = invoke @may(v0), block4, block5
block4:
 v6 = load.i64 v2
 v7 = iadd v6, v5
 return v7
block5:
 v8, v9 = landingpad cleanup
 v10 = load.i64 v2
 call @sink(v10)
 trap
}";
    let before = keel_ir::parse(&format!("{DECLS}{body}")).unwrap();
    for pass in PASSES {
        let m = promoted(body, pass);
        let f = f(&m);
        // The function's two parameters, and one each for block2 and block3.
        assert_eq!((memory(f), params(f)), (0, 4), "{pass}");
        assert_eq!(f.num_blocks(), 6, "{pass}");
        assert_eq!(sunk(f), ["v1"], "{pass}");
        for args in [[0, 0], [5, 7], [5, 70]] {
            assert_eq!(result(&m, &args), result(&before, &args), "{pass}");
        }
    }
}

/// A loop with two invokes that unwind to block6, which reads ss0. `update`
/// adds to ss0 in `block3`, between the invokes on odd iterations only, or
/// in `block5`, after both.
fn shared_pad_loop(update: &str) -> String {
    let add = " v9 = load.i64 v2\n v10 = iadd v9, v6\n store v10, v2\n";
    let (between, after) = if update == "block3" {
        (add, "")
    } else {
        ("", add)
    };
    format!(
        "func @f(i64, i64) -> i64 personality @personality {{
 ss0 = stack_slot 8, align 8
 ss1 = stack_slot 8, align 8
block0(v0: i64, v1: i64):
 v2 = stack_addr ss0
 v3 = stack_addr ss1
 store v1, v2
 v4 = iconst.i64 0
 store v4, v3
 jump block1
block1:
 v5 = load.i64 v3
 v6 = invoke @may(v5), block2, block6
block2:
 v7 = iconst.i64 1
 v8 = and v5, v7
 brif v8, block3, block4
block3:
{between} jump block4
block4:
 v11 = invoke @may(v6), block5, block6
block5:
{after} v12 = iadd v5, v7
 store v12, v3
 v13 = icmp.ult v12, v0
 brif v13, block1, block7
block6:
 v14, v15 = landingpad cleanup
 v16 = load.i64 v2
 call @sink(v16)
 trap
block7:
 v17 = load.i64 v2
 v18 = iadd v17, v11
 return v18
}}"
    )
}

#[test]
fn a_shared_landing_pad_in_a_loop_reads_the_header_value() {
    // ss0 changes after the second invoke only. Within one iteration both
    // invokes carry the value the header received, and the pad reads that.
    let body = shared_pad_loop("block5");
    let before = keel_ir::parse(&format!("{DECLS}{body}")).unwrap();
    for pass in PASSES {
        let m = promoted(&body, pass);
        let f = f(&m);
        assert_eq!(memory(f), 0, "{pass}");
        let header = f.blocks().nth(1).unwrap();
        let [value] = sunk(f).try_into().unwrap();
        let param = f
            .block_params(header)
            .iter()
            .find(|p| p.to_string() == value);
        assert!(param.is_some(), "{pass}: {f}");
        for args in [[0, 9], [1, 9], [6, 2]] {
            assert_eq!(result(&m, &args), result(&before, &args), "{pass}");
        }
    }
}

#[test]
fn a_write_on_one_path_between_two_invokes_keeps_the_pad_field_in_memory() {
    // On odd iterations block3 adds to ss0 between the invokes, so they
    // carry different values into block6. ss1 is not read there.
    let body = shared_pad_loop("block3");
    let before = keel_ir::parse(&format!("{DECLS}{body}")).unwrap();
    for pass in PASSES {
        let m = promoted(&body, pass);
        let f = f(&m);
        // ss0 keeps its two stores and three loads.
        assert_eq!(memory(f), 5, "{pass}");
        let text = f.to_string();
        assert!(text.contains("v16 = load.i64 v2"), "{pass}: {text}");
        assert!(!text.contains("load.i64 v3"), "{pass}: {text}");
        for args in [[0, 9], [1, 9], [6, 2]] {
            assert_eq!(result(&m, &args), result(&before, &args), "{pass}");
        }
    }
}

#[test]
fn a_shared_landing_pad_that_writes_its_field_and_returns_to_an_invoke_keeps_it_in_memory() {
    // block3 jumps back to block1, so an exception from the second invoke
    // can arrive after block3 has run. With the store, block3 then reads its
    // own value and not the one block0 left.
    let body = |store: &str| {
        format!(
            "func @f(i64, i64) -> i64 personality @personality {{
 ss0 = stack_slot 8, align 8
block0(v0: i64, v1: i64):
 v2 = stack_addr ss0
 store v1, v2
 v3 = invoke @may(v0), block1, block3
block1:
 v4 = invoke @may(v0), block2, block3
block2:
 v5 = load.i64 v2
 v6 = iadd v5, v4
 return v6
block3:
 v7, v8 = landingpad catch null
 v9 = load.i64 v2
 call @sink(v9)
{store} jump block1
}}"
        )
    };
    for pass in PASSES {
        let reading = body("");
        let m = promoted(&reading, pass);
        let f = f(&m);
        assert_eq!((memory(f), sunk(f)), (0, vec!["v1".to_string()]), "{pass}");
        let before = keel_ir::parse(&format!("{DECLS}{reading}")).unwrap();
        assert_eq!(result(&m, &[5, 7]), result(&before, &[5, 7]), "{pass}");

        let writing = body(" store v0, v2\n");
        let before = keel_ir::parse(&format!("{DECLS}{writing}")).unwrap();
        assert_eq!(
            promoted(&writing, pass).to_string(),
            before.to_string(),
            "{pass}"
        );
    }
}

#[test]
fn a_write_between_two_invokes_keeps_the_field_of_their_landing_pad_in_memory() {
    // block1 stores to ss0 between the invokes, so they unwind to block4
    // with different values. ss1 is not read there and is promoted.
    let body = "func @f(i64, i64) -> i64 personality @personality {
 ss0 = stack_slot 8, align 8
 ss1 = stack_slot 8, align 8
block0(v0: i64, v1: i64):
 v2 = stack_addr ss0
 v3 = stack_addr ss1
 store v1, v2
 store v0, v3
 v4 = invoke @may(v0), block1, block4
block1:
 v5 = load.i64 v2
 v6 = iadd v5, v4
 store v6, v2
 v7 = load.i64 v3
 v8 = invoke @may(v7), block2, block4
block2:
 v9 = load.i64 v2
 v10 = load.i64 v3
 v11 = iadd v9, v10
 v12 = iadd v11, v8
 return v12
block4:
 v13, v14 = landingpad cleanup
 v15 = load.i64 v2
 call @sink(v15)
 trap
}";
    let before = keel_ir::parse(&format!("{DECLS}{body}")).unwrap();
    for pass in PASSES {
        let m = promoted(body, pass);
        let f = f(&m);
        // ss0 keeps its two stores and three loads.
        assert_eq!((memory(f), params(f), f.num_blocks()), (5, 2, 4), "{pass}");
        let text = f.to_string();
        assert!(text.contains("v15 = load.i64 v2"), "{pass}: {text}");
        assert!(!text.contains("load.i64 v3"), "{pass}: {text}");
        for args in [[0, 0], [5, 7]] {
            assert_eq!(result(&m, &args), result(&before, &args), "{pass}");
        }
    }
}

#[test]
fn a_function_without_a_promotable_field_keeps_its_edges() {
    // ss0 escapes into the invoke. The shared normal destination is not
    // split for a field that stays in memory.
    let body = "decl @take(ptr) -> i64
func @f(i64, i64) -> i64 personality @personality {
 ss0 = stack_slot 8, align 8
block0(v0: i64, v1: i64):
 v2 = stack_addr ss0
 store v1, v2
 jump block1
block1:
 v3 = load.i64 v2
 v4 = icmp.ult v3, v0
 brif v4, block2, block3
block2:
 v5 = invoke @take(v2), block1, block4
block3:
 return v3
block4:
 v6, v7 = landingpad cleanup
 trap
}";
    let before = keel_ir::parse(&format!("{DECLS}{body}")).unwrap();
    for pass in PASSES {
        assert_eq!(
            promoted(body, pass).to_string(),
            before.to_string(),
            "{pass}"
        );
    }
}

#[test]
fn an_invoke_that_returns_twice_keeps_every_field_in_memory() {
    let body = "decl @again() -> i64 returns_twice
func @f(i64, i64) -> i64 personality @personality {
 ss0 = stack_slot 8, align 8
block0(v0: i64, v1: i64):
 v2 = stack_addr ss0
 store v1, v2
 v3 = invoke @again(), block1, block2
block1:
 v4 = load.i64 v2
 return v4
block2:
 v5, v6 = landingpad cleanup
 trap
}";
    let before = keel_ir::parse(&format!("{DECLS}{body}")).unwrap();
    for pass in PASSES {
        assert_eq!(
            promoted(body, pass).to_string(),
            before.to_string(),
            "{pass}"
        );
    }
}
