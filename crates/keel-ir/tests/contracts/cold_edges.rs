//! The `[cold]` mark of branch destinations.
use keel_ir::{InstData, parse, verify_module};

const SOURCE: &str = "func @f(i64) -> i64 {
block0(v0: i64):
    brif v0, block1, block2(v0)[cold]
block1:
    return v0
block2(v1: i64):
    return v1
}
";

#[test]
fn a_cold_edge_round_trips_and_does_not_affect_equality() {
    let module = parse(SOURCE).unwrap();
    verify_module(&module).unwrap();
    let text = module.to_string();
    assert!(text.contains("block1, block2(v0)[cold]"), "{text}");
    assert_eq!(parse(&text).unwrap().to_string(), text);

    let f = &module.functions[0];
    let term = *f.block_insts(f.entry_block().unwrap()).last().unwrap();
    let InstData::Brif { dests, .. } = f.inst_data(term) else {
        panic!("not a branch");
    };
    let mut other = dests[1].clone();
    other.cold = false;
    assert_eq!(dests[1], other);
}

#[test]
fn other_marks_are_rejected() {
    assert!(parse(&SOURCE.replace("[cold]", "[warm]")).is_err());
}
