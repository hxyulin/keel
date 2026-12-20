use keel_ir::{InstData, Type};
use keel_ir_interp::{Interpreter, Outcome, Val};

/// Loads `order.len()` bytes of `v0` from the highest part of the result to
/// the lowest, with `between` after the first load.
fn loads(order: &[i64], flags: &str, between: &str) -> String {
    let mut body = String::new();
    let last = order.len() - 1;
    for (i, offset) in order.iter().enumerate() {
        let v = 10 * (i + 1);
        body += &format!(
            " v{v} = iconst.i64 {offset}\n v{} = ptradd v0, v{v}\n v{} = load.i8 {flags} v{}\n",
            v + 1,
            v + 2,
            v + 1
        );
        if i == 0 {
            body += between;
        }
        body += &format!(
            " v{} = uext.i64 v{}\n v{} = iconst.i64 {}\n v{} = shl v{}, v{}\n",
            v + 3,
            v + 2,
            v + 4,
            8 * (last - i),
            v + 5,
            v + 3,
            v + 4
        );
        if i > 0 {
            let left = if i == 1 { v - 5 } else { v - 4 };
            body += &format!(" v{} = or v{left}, v{}\n", v + 6, v + 5);
        }
    }
    let result = 10 * (last + 1) + 6;
    format!("func @f(ptr) -> i64 {{\nblock0(v0: ptr):\n{body} return v{result}\n}}")
}

fn stores(order: &[i64], flags: &str, between: &str) -> String {
    let mut body = String::new();
    for (i, offset) in order.iter().enumerate() {
        let v = 10 * (i + 1);
        body += &format!(
            " v{v} = iconst.i64 {offset}\n v{} = ptradd v0, v{v}\n v{} = iconst.i64 {}\n v{} = ushr v1, v{}\n v{} = trunc.i8 v{}\n store {flags} v{}, v{}\n",
            v + 1,
            v + 2,
            8 * i,
            v + 3,
            v + 2,
            v + 4,
            v + 3,
            v + 4,
            v + 1
        );
        if i == 0 {
            body += between;
        }
    }
    format!("func @f(ptr, i64) {{\nblock0(v0: ptr, v1: i64):\n{body} return\n}}")
}

fn accesses(module: &keel_ir::Module) -> Vec<Type> {
    let f = &module.functions[0];
    f.layout_insts()
        .filter_map(|(_, i)| match f.inst_data(i) {
            InstData::Load { ty, .. } => Some(*ty),
            InstData::Store { value, .. } => Some(f.value_type(*value)),
            _ => None,
        })
        .collect()
}

const MEMORY: [u8; 9] = [9, 0x80, 0x01, 0xff, 0x34, 0x12, 0x7f, 0xfe, 0x55];

#[test]
fn byte_assembly_and_byte_stores_use_exactly_their_bytes() {
    for (size, ty) in [(2, Type::I16), (4, Type::I32), (8, Type::I64)] {
        let little: Vec<i64> = (0..size).rev().collect();
        let big: Vec<i64> = (0..size).collect();
        for (order, flags) in [(&little, "trap_ub"), (&big, "trap_ub"), (&big, "notrap")] {
            let (before, after) = super::optimize(&loads(order, flags, ""));
            assert_eq!(accesses(&after), [ty], "{after}");
            let call = |module: &keel_ir::Module| {
                let mut interp = Interpreter::new(module);
                // Deliberately unaligned, with no accessible byte to spare.
                let mem = interp
                    .memory_mut()
                    .alloc_bytes(&MEMORY[..1 + size as usize], 1);
                interp.call("f", &[Val::Ptr(mem + 1)])
            };
            assert!(matches!(call(&before), Outcome::Return(_)));
            assert_eq!(call(&before), call(&after), "{after}");

            let (before, after) = super::optimize(&stores(order, flags, ""));
            assert_eq!(accesses(&after), [ty], "{after}");
            let call = |module: &keel_ir::Module| {
                let mut interp = Interpreter::new(module);
                let mem = interp.memory_mut().alloc_bytes(&vec![0; size as usize], 1);
                let value = Val::I64(0x8877_6655_4433_2211);
                assert_eq!(
                    interp.call("f", &[Val::Ptr(mem), value]),
                    Outcome::Return(vec![])
                );
                interp.memory_mut().read(mem, size as u64).unwrap().to_vec()
            };
            assert_eq!(call(&before), call(&after), "{after}");
        }
    }
}

#[test]
fn byte_accesses_keep_faults_effects_gaps_and_shared_values() {
    let shared =
        loads(&[0, 1], "trap_ub", "").replace("return v26", "v30 = xor v26, v13\n return v30");
    let cases = [
        loads(&[0, 1], "", ""),
        loads(&[0, 1], "volatile", ""),
        loads(&[0, 1], "trap_ub", "store v12, v0\n"),
        loads(&[0, 1], "trap_ub", "v99 = load.i8 v0\n"),
        loads(&[0, 2], "trap_ub", ""),
        loads(&[0, 0], "trap_ub", ""),
        loads(&[2, 0, 1], "trap_ub", ""),
        loads(&[0, 1], "trap_ub", "").replace("uext", "sext"),
        shared,
        stores(&[0, 1], "", ""),
        stores(&[0, 1], "volatile", ""),
        stores(&[0, 1], "trap_ub", "v99 = load.i8 trap_ub v0\n"),
        stores(&[0, 1], "trap_ub", "store trap_ub v0, v0\n"),
        stores(&[0, 2], "trap_ub", ""),
        stores(&[0, 0], "trap_ub", ""),
    ];
    for source in cases {
        let (before, after) = super::optimize(&source);
        assert_eq!(accesses(&before), accesses(&after), "{source}\n{after}");
    }
}

#[test]
fn a_shifted_out_first_byte_keeps_the_loads_apart() {
    // The wide load gives bytes 1 to 3 of the result only.
    let (before, after) = super::optimize(
        "func @f(ptr) -> i32 {
        block0(v0: ptr):
            v1 = load.i32 trap_ub v0
            v2 = bswap v1
            v3 = iconst.i32 8
            v4 = shl v2, v3
            v5 = iconst.i64 4
            v6 = ptradd v0, v5
            v7 = load.i8 trap_ub v6
            v8 = uext.i32 v7
            v9 = or v4, v8
            return v9
        }",
    );
    let [old, new] = [&before, &after].map(|module| {
        let mut interp = Interpreter::new(module);
        let mem = interp.memory_mut().alloc_bytes(&MEMORY[..5], 1);
        interp.call("f", &[Val::Ptr(mem)])
    });
    assert_eq!(old, Outcome::Return(vec![Val::I32(0x8001_ff34u32 as _)]));
    assert_eq!(old, new, "{after}");
}

const FIELDS: &str = "func @f(ptr, i8, i32) {
block0(v0: ptr, v1: i8, v2: i32):
    v3 = iconst.i64 3
    v4 = ptradd v0, v3
    v5 = load.i8 trap_ub v4
    v6 = iconst.i8 63
    v7 = and v5, v6
    v8 = or v7, v1
    store trap_ub v8, v4
    v9 = load.i32 trap_ub v0
    v10 = iconst.i32 -1073741824
    v11 = and v9, v10
    v12 = or v11, v2
    store trap_ub v12, v0
    return
}";

#[test]
fn covering_store_uses_only_the_selected_bits_of_the_narrow_write() {
    for source in [
        FIELDS.to_owned(),
        FIELDS.replace("store trap_ub v8", "store trap_ub v7"),
        FIELDS
            .replace("i64 3", "i64 1")
            .replace("-1073741824", "49152")
            .replace("trap_ub", "notrap"),
    ] {
        let (before, after) = super::optimize(&source);
        if source.contains("trap_ub") {
            assert_eq!(
                accesses(&after),
                [Type::I8, Type::I32, Type::I32],
                "{after}"
            );
        } else {
            assert_eq!(accesses(&after), [Type::I32], "{after}");
        }
        for field in [0, 0x3f, 0x40, 0x80, 0xff] {
            let call = |module: &keel_ir::Module| {
                let mut interp = Interpreter::new(module);
                let ptr = interp.memory_mut().alloc_bytes(&MEMORY, 1);
                let args = [Val::Ptr(ptr + 1), Val::I8(field), Val::I32(0x1200_0042)];
                assert_eq!(interp.call("f", &args), Outcome::Return(vec![]));
                interp
                    .memory_mut()
                    .read(ptr, MEMORY.len() as u64)
                    .unwrap()
                    .to_vec()
            };
            assert_eq!(call(&before), call(&after), "{after}");
        }
    }
}

#[test]
fn field_stores_require_full_coverage_and_an_unobservable_intermediate_write() {
    for source in [
        FIELDS.replace("i64 3", "i64 4"),
        FIELDS.replace("-1073741824", "-1073741823"),
        FIELDS.replace("v12, v0", "v12, v4"),
        FIELDS.replace("or v11, v2", "or v11, v9"),
        FIELDS.replace("store trap_ub v8", "store volatile v8"),
        FIELDS.replace("load.i32 trap_ub", "load.i32 volatile"),
        FIELDS.replace("store trap_ub v12", "store v12"),
        FIELDS.replace("v9 = load", "v13 = load.i8 v4\n    v9 = load"),
        FIELDS.replace(
            "store trap_ub v12",
            "v13 = load.i8 volatile v4\n    store trap_ub v12",
        ),
    ] {
        let (before, after) = super::optimize(&source);
        assert_eq!(accesses(&before), accesses(&after), "{source}\n{after}");
    }
}
