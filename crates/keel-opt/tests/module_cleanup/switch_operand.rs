//! `switch-operand` drops a second copy of a switch's operand.
use keel_ir::{Module, parse, verify_module};
use keel_ir_interp::{Interpreter, Val};

/// A byte-code loop: each handler reads the next code and dispatches again.
/// `narrow` computes the copy that the dispatch block also takes.
fn interpreter(narrow: &str) -> String {
    let next = |n: u32, pc: &str| {
        format!(
            " v{n} = load.i8 {pc}\n v{a} = uext.i64 v{n}\n v{b} = {narrow} v{n}\n v{c} = iconst.i64 1\n v{d} = ptradd {pc}, v{c}\n",
            a = n + 1,
            b = n + 2,
            c = n + 3,
            d = n + 4
        )
    };
    let mut text = format!(
        "func @f(ptr) -> i32 {{\nblock0(v0: ptr):\n v1 = iconst.i32 0\n{} jump block1(v11, v14, v1, v12)\n",
        next(10, "v0")
    );
    // Codes 1 and 2 share a handler, 3 has its own, 4 enters the block that
    // the others join, and 5 to 8 stop.
    text += "block1(v2: i64, v3: ptr, v4: i32, v5: i32):
 switch v2, block9(v4), [1: block2, 2: block2, 3: block3, 4: block4(v4), 5: block5, 6: block5, 7: block5, 8: block5]
block2:
 v20 = iadd v4, v5
 jump block4(v20)
block3:
 v21 = imul v5, v5
 v22 = iadd v4, v21
 jump block4(v22)
block4(v23: i32):
 v24 = iconst.i32 10
 v25 = imul v23, v24
 v26 = iadd v25, v5
";
    text += &format!("{} jump block1(v31, v34, v26, v32)\n", next(30, "v3"));
    text += "block5:
 v40 = iadd v4, v5
 return v40
block9(v41: i32):
 return v41
}";
    text
}

fn run(source: &str) -> (Module, Module) {
    let base = parse(source).unwrap();
    verify_module(&base).unwrap();
    let mut module = base.clone();
    keel_opt::run_passes(&mut module, &["switch-operand", "dce"]).unwrap();
    verify_module(&module).unwrap();
    (base, module)
}

fn dispatch(module: &Module) -> usize {
    let f = &module.functions[0];
    let block = f.blocks().nth(1).unwrap();
    f.block_params(block).len()
}

#[test]
fn handlers_compute_the_operand_instead_of_receiving_it() {
    let (base, module) = run(&interpreter("uext.i32"));
    assert_eq!((dispatch(&base), dispatch(&module)), (4, 3), "{module}");
    let programs: [&[u8]; 6] = [
        &[5],
        &[0],
        &[1, 2, 3, 6],
        &[4, 4, 1, 8],
        &[3, 4, 9],
        &[2, 7],
    ];
    for program in programs {
        let run = |module: &Module| {
            let mut interpreter = Interpreter::new(module);
            let code = interpreter.memory_mut().alloc_bytes(program, 1);
            interpreter.call("f", &[Val::Ptr(code)])
        };
        assert_eq!(run(&module), run(&base), "{program:?}");
    }
}

#[test]
fn a_copy_that_differs_from_the_operand_stays() {
    // Codes above 127 widen differently.
    let (_, module) = run(&interpreter("sext.i32"));
    assert_eq!(dispatch(&module), 4, "{module}");
    // The first dispatch passes another value.
    let source =
        interpreter("uext.i32").replace("block1(v11, v14, v1, v12)", "block1(v11, v14, v1, v1)");
    let (_, module) = run(&source);
    assert_eq!(dispatch(&module), 4, "{module}");
}
