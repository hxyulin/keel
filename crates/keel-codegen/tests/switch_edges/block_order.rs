//! Block placement by estimated frequencies.
use keel_codegen::regalloc::{AllocationTier, CallSiteAllocator};
use keel_codegen::{CodegenGoal, CodegenPipeline, EmissionOptions, Request, SelectionTier, Target};

/// The blocks of `@f` in the order they are emitted, the entry block first.
fn order(source: &str, target: Target, emission: EmissionOptions) -> Vec<u32> {
    let module = keel_ir::parse(source).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let pipeline = CodegenPipeline {
        selector: &SelectionTier::Full,
        allocator: &CallSiteAllocator {
            base: AllocationTier::Bounded,
        },
    };
    let request = Request::new(target, pipeline).emission(emission);
    let text = request.text(&module).unwrap();
    text.lines()
        .filter_map(|line| {
            line.strip_suffix(':')?
                .rsplit_once("f_block")?
                .1
                .parse()
                .ok()
        })
        .collect()
}

fn placed() -> EmissionOptions {
    let mut emission = EmissionOptions::default();
    emission.place_blocks = true;
    emission
}

const TARGETS: [Target; 3] = [
    Target::Aarch64AppleDarwin,
    Target::Aarch64LinuxGnu,
    Target::X86_64LinuxGnu,
];

#[test]
fn cold_paths_follow_the_return_and_keep_their_order() {
    // The check in front of the loop fails into block1, and the one in it into
    // block4, which only leads to a cold call.
    let source = "decl @fail() noreturn
decl @grow(ptr, i64) cold
func @f(ptr, i64) -> i64 {
block0(v0: ptr, v1: i64):
    brif v1, block2, block1
block1:
    call @fail()
    trap
block2:
    v2 = iconst.i64 0
    jump block3(v2, v2)
block3(v3: i64, v4: i64):
    v5 = iconst.i64 3
    v6 = shl v3, v5
    v7 = ptradd v0, v6
    v8 = load.i64 v7
    brif v8, block6, block4
block4:
    jump block5
block5:
    call @grow(v0, v3)
    jump block6
block6:
    v9 = iadd v4, v8
    v10 = iconst.i64 1
    v11 = iadd v3, v10
    v12 = icmp.ult v11, v1
    brif v12, block3(v11, v9), block7
block7:
    return v9
}";
    for target in TARGETS {
        let before = order(source, target, EmissionOptions::default());
        let after = order(source, target, placed());
        let place = |blocks: &[u32], block| blocks.iter().position(|&b| b == block).unwrap();
        let last = place(&after, 7);
        for (hot, cold) in [(2, 1), (6, 4), (6, 5)] {
            assert!(place(&after, hot) < last, "{target:?} {after:?}");
            assert!(place(&after, cold) > last, "{target:?} {after:?}");
        }
        assert_eq!(place(&after, 5), place(&after, 4) + 1, "{after:?}");
        assert_eq!(place(&after, 6), place(&after, 3) + 1, "{after:?}");
        assert_ne!(before, after);
        // The same blocks, each once.
        let sorted = |mut blocks: Vec<u32>| {
            blocks.sort_unstable();
            blocks
        };
        assert_eq!(sorted(before), sorted(after));
    }
}

#[test]
fn functions_for_size_and_without_optimization_keep_the_order() {
    let source = "decl @fail() noreturn
func @f(i64) -> i64 ATTRS {
block0(v0: i64):
    brif v0, block2, block1
block1:
    call @fail()
    trap
block2:
    v1 = iconst.i64 7
    v2 = udiv v1, v0
    return v2
}";
    let mut size = placed();
    size.goal = CodegenGoal::Size;
    for target in TARGETS {
        let plain = source.replace("ATTRS ", "");
        let mut small = EmissionOptions::default();
        small.goal = CodegenGoal::Size;
        assert_eq!(order(&plain, target, size), order(&plain, target, small));
        for attrs in ["optnone", "cold", "optimize(\"Os\")"] {
            let source = source.replace("ATTRS", attrs);
            assert_eq!(
                order(&source, target, placed()),
                order(&source, target, EmissionOptions::default()),
                "{attrs}"
            );
        }
    }
}

#[test]
fn a_loop_stays_together_when_its_exit_is_written_first() {
    let source = "func @f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
    jump block1(v0)
block1(v2: i64):
    v3 = icmp.ugt v2, v1
    brif v3, block2, block3
block2:
    v4 = imul v2, v0
    return v4
block3:
    v5 = iadd v2, v2
    v6 = iconst.i64 9
    v7 = xor v5, v6
    brif v7, block4, block5
block4:
    v8 = iadd v7, v0
    jump block1(v8)
block5:
    v9 = isub v5, v1
    jump block1(v9)
}";
    for target in TARGETS {
        let blocks = order(source, target, placed());
        assert_eq!(blocks.last(), Some(&2), "{target:?} {blocks:?}");
    }
}

#[test]
fn the_expected_edge_falls_through() {
    let source = "decl @g(i64) -> i64
func @f(i64) -> i64 {
block0(v0: i64):
    brif v0, block1A, block2B
block1:
    v1 = call @g(v0)
    jump block3(v1)
block2:
    v4 = call @g(v0)
    jump block3(v4)
block3(v2: i64):
    v3 = iadd v2, v0
    return v3
}";
    for target in TARGETS {
        for (first, second, cold) in [("[cold]", "", 1), ("", "[cold]", 2)] {
            let source = source.replace("1A", &format!("1{first}"));
            let source = source.replace("2B", &format!("2{second}"));
            let after = order(&source, target, placed());
            assert_eq!(after.last(), Some(&cold), "{target:?} {after:?}");
        }
    }
}
