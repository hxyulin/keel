//! Maps that store or load at an offset from their counter, such as a fill
//! that appends to what an array already holds.
use keel_ir::{InstData, Module};
use keel_ir_interp::{Interpreter, Outcome, Val};
use keel_opt::VectorTarget;

const CELLS: u64 = 112;

/// `to[counter + d] = from[counter + s]`, or a fill with 7 without `from`.
/// The counter runs from `start` to `n`.
fn source(to: &str, from: Option<&str>) -> String {
    let value = from.map_or(" v20 = iconst.i32 7".to_owned(), |from| {
        format!(
            " v21 = {from}\n v22 = shl v21, v10\n v23 = ptradd v1, v22\n v20 = load.i32 trap_ub v23"
        )
    });
    format!(
        "func @f(ptr, ptr, i64, i64, i64, i64) {{
block0(v0: ptr, v1: ptr, v2: i64, v3: i64, v4: i64, v5: i64):
 jump block1(v4)
block1(v6: i64):
 v7 = icmp.ult v6, v5
 brif v7, block2, block3
block2:
 v10 = iconst.i64 2
 v11 = iconst.i64 5
{value}
 v12 = {to}
 v13 = shl v12, v10
 v14 = ptradd v0, v13
 store trap_ub v20, v14
 v15 = iconst.i64 1
 v16 = iadd v6, v15
 jump block1(v16)
block3:
 return
}}"
    )
}

fn optimize(source: &str, target: VectorTarget) -> Module {
    let mut m = keel_ir::parse(source).unwrap();
    keel_ir::verify_module(&m).unwrap();
    keel_opt::run_passes_for_target(&mut m, &["loop-vectorize"], target).unwrap();
    keel_ir::verify_module(&m).unwrap();
    m
}

fn packed(m: &Module) -> bool {
    let f = &m.functions[0];
    f.layout_insts().any(|(_, i)| {
        matches!(*f.inst_data(i), InstData::Store { value, .. } if f.value_type(value).is_vector())
    })
}

/// Both pointers point into one array, so every overlap occurs.
fn run(m: &Module, to: u64, from: u64, [d, s, start, n]: [u64; 4]) -> (Outcome, Vec<u8>) {
    let mut interp = Interpreter::new(m);
    let cells: Vec<u8> = (100..100 + CELLS as u32)
        .flat_map(u32::to_le_bytes)
        .collect();
    let array = interp.memory_mut().alloc_bytes(&cells, 16);
    let args = [
        Val::Ptr(array + 4 * to),
        Val::Ptr(array + 4 * from),
        Val::I64(d),
        Val::I64(s),
        Val::I64(start),
        Val::I64(n),
    ];
    let outcome = interp.call("f", &args);
    (
        outcome,
        interp.memory().read(array, 4 * CELLS).unwrap().to_vec(),
    )
}

#[test]
fn maps_at_an_offset_match_at_every_length_and_overlap() {
    for target in [VectorTarget::Aarch64Neon, VectorTarget::X86Sse2] {
        for (to, from) in [
            ("iadd v6, v2", None),
            ("iadd v2, v6", None),
            ("iadd v6, v11", None),
            ("isub v6, v11", None),
            ("iadd v6, v2", Some("iadd v6, v3")),
            ("iadd v6, v2", Some("iadd v6, v11")),
            ("iadd v6, v11", Some("iadd v6, v3")),
        ] {
            let source = source(to, from);
            let original = keel_ir::parse(&source).unwrap();
            let optimized = optimize(&source, target);
            assert!(packed(&optimized), "{source}");
            for (d, s) in [
                (0, 0),
                (4, 4),
                (1, 0),
                (0, 1),
                (2, 30),
                (30, 2),
                (3u64.wrapping_neg(), 1),
            ] {
                for (start, n) in [(0, 0), (0, 3), (0, 16), (0, 17), (0, 31), (1, 30), (9, 8)] {
                    for (to, from) in [(8, 8), (9, 8), (8, 11), (8, 40)] {
                        let args = [d, s, start, n];
                        assert_eq!(
                            run(&optimized, to, from, args),
                            run(&original, to, from, args),
                            "{to} {from} {args:?}\n{source}\n{optimized}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn offsets_that_change_in_the_loop_stay_scalar() {
    for to in ["iadd v6, v6", "isub v2, v6", "xor v6, v2"] {
        let m = optimize(&source(to, None), VectorTarget::Aarch64Neon);
        assert!(!packed(&m), "{m}");
    }
}
