use keel_ir::InstData as D;
const FIXTURE: &str = include_str!("stack_cache/fields.keel");
#[test]
fn promotion_requires_disjoint_reads_and_keeps_initializer_values() {
    // The initializer's returned pointer may alias the slot. Entry pointer
    // parameters, in contrast, predate this activation's fixed objects.
    for external in [false, true] {
        let text = FIXTURE
            .replace("(i64, i64) -> i64", "(i64, i64, ptr) -> i64")
            .replace("v1: i64):", "v1: i64, v30: ptr):");
        let text = if external {
            text.replace(" v3\n", " v30\n")
        } else {
            text
        };
        let mut m = keel_ir::parse(&text).unwrap();
        keel_ir::verify_module(&m).unwrap();
        let before = m.to_string();
        keel_opt::run_passes(&mut m, &["stack-promote", "phi-simplify", "dce"]).unwrap();
        keel_ir::verify_module(&m).unwrap();
        for f in &m.functions {
            let stores = f
                .layout_insts()
                .filter(|&(_, i)| matches!(f.inst_data(i), D::Store { .. }))
                .count();
            assert_eq!(stores, usize::from(!external), "{m}");
            assert_eq!(
                f.layout_insts()
                    .filter(|&(_, i)| matches!(f.inst_data(i), D::Call { .. }))
                    .count(),
                1
            );
            if external {
                let entry = f.entry_block().unwrap();
                assert!(f.layout_insts().any(|(b, i)| b == entry
                    && matches!(f.inst_data(i), D::Load { flags, .. } if flags.notrap)));
                assert!(!f.layout_insts().any(|(b, i)| b != entry
                    && matches!(f.inst_data(i), D::Load { flags, .. } if flags.notrap)));
            }
        }
        if !external {
            assert_eq!(before, m.to_string());
        }
    }
}

#[test]
fn captured_pointer_fields_use_the_target_pointer_width() {
    let source = "decl @init(ptr,ptr)
func @p(i64,ptr) -> ptr {
 ss0 = stack_slot 8, align 8
block0(v0: i64,v1: ptr):
 v2 = stack_addr ss0
 call @init(v2,v1)
 v3 = iconst.i64 0
 jump block1(v3)
block1(v4: i64):
 v5 = icmp.ult v4,v0
 brif v5,block2,block3
block2:
 v6 = load.ptr v2
 store v1,v2
 v7 = iconst.i64 1
 v8 = iadd v4,v7
 jump block1(v8)
block3:
 v9 = load.ptr v2
 return v9
}";
    let mut m = keel_ir::parse(source).unwrap();
    keel_opt::run_passes(&mut m, &["stack-promote", "phi-simplify", "dce"]).unwrap();
    keel_ir::verify_module(&m).unwrap();
    let f = &m.functions[0];
    let entry = f.entry_block().unwrap();
    assert!(
        f.layout_insts().any(|(b, i)| b == entry
            && matches!(
                f.inst_data(i),
                D::Load {
                    ty: keel_ir::Type::Ptr,
                    ..
                }
            )),
        "{m}"
    );
    assert!(
        !f.layout_insts()
            .any(|(b, i)| b != entry && matches!(f.inst_data(i), D::Load { .. })),
        "{m}"
    );
}

/// A function with an invoke is not cached. An invoke is a call, which may
/// write the captured slot, and no cached field could reach its destinations:
/// they take no arguments. The same loop without the invoke is cached.
#[test]
fn a_function_with_an_invoke_is_not_cached() {
    let source = |step: &str, pad: &str| {
        format!(
            "decl @init(ptr,ptr)
decl @may()
decl @personality()
func @p(i64,ptr) -> ptr personality @personality {{
 ss0 = stack_slot 8, align 8
block0(v0: i64,v1: ptr):
 v2 = stack_addr ss0
 call @init(v2,v1)
 v3 = iconst.i64 0
 jump block1(v3)
block1(v4: i64):
 v5 = icmp.ult v4,v0
 brif v5,block2,block3
block2:
 v6 = load.ptr v2
 store v1,v2
{step}block4:
 v7 = iconst.i64 1
 v8 = iadd v4,v7
 jump block1(v8)
block3:
 v9 = load.ptr v2
 return v9
{pad}}}"
        )
    };
    let run = |text: &str| {
        let mut m = keel_ir::parse(text).unwrap();
        keel_ir::verify_module(&m).unwrap();
        let before = m.to_string();
        keel_opt::run_passes(&mut m, &["stack-promote", "phi-simplify", "dce"]).unwrap();
        keel_ir::verify_module(&m).unwrap();
        (before, m.to_string())
    };
    let (before, after) = run(&source(
        " invoke @may(),block4,block5\n",
        "block5:\n v10,v11 = landingpad cleanup\n trap\n",
    ));
    assert_eq!(before, after);
    let (before, after) = run(&source(" jump block4\n", ""));
    assert_ne!(before, after);
    assert!(!after.contains("store"), "{after}");
}

/// A slot with lifetime markers is not cached, since the cut can come before
/// its start. Its markers do not stop another slot from being cached.
#[test]
fn marked_slots_are_ineligible_without_blocking_others() {
    let source = "decl @init(ptr,ptr)
func @f(i64) -> i64 {
 ss0 = stack_slot 8, align 8
 ss1 = stack_slot 8, align 8
block0(v0: i64):
 v1 = stack_addr ss0
 v2 = stack_addr ss1
 call @init(v1,v2)
 v3 = iconst.i64 0
 jump block1(v3)
block1(v4: i64):
 v5 = icmp.ult v4,v0
 brif v5,block2,block3
block2:
 v6 = load.i64 v1
 v7 = load.i64 v2
 v8 = iadd v6,v7
 v9 = iadd v4,v8
 intrinsic lifetime_end(v2)
 intrinsic lifetime_start(v2)
 jump block1(v9)
block3:
 return v4
}";
    let mut m = keel_ir::parse(source).unwrap();
    keel_ir::verify_module(&m).unwrap();
    keel_opt::run_passes(&mut m, &["stack-promote", "phi-simplify", "dce"]).unwrap();
    keel_ir::verify_module(&m).unwrap();
    let f = &m.functions[0];
    let entry = f.entry_block().unwrap();
    let loop_loads = f
        .layout_insts()
        .filter(|&(b, i)| b != entry && matches!(f.inst_data(i), D::Load { .. }))
        .count();
    // ss0's load moves to the entry block; ss1's stays in the loop.
    assert_eq!(loop_loads, 1, "{m}");
    assert!(f.layout_insts().any(
        |(b, i)| b == entry && matches!(f.inst_data(i), D::Load { flags, .. } if flags.notrap)
    ));
}

/// The first instruction after the initializer call may itself be a load the
/// pass removes. Every cached field still gets its initial load.
#[test]
fn fields_are_read_before_the_first_cached_access_is_removed() {
    let source = "decl @init(ptr,ptr)
func @f(i64) -> i64 {
 ss0 = stack_slot 8, align 8
 ss1 = stack_slot 8, align 8
block0(v0: i64):
 v1 = stack_addr ss0
 v2 = stack_addr ss1
 call @init(v1,v2)
 v3 = load.i64 v1
 jump block1(v3)
block1(v4: i64):
 v5 = icmp.ult v4,v0
 brif v5,block2,block3
block2:
 v6 = load.i64 v1
 v7 = load.i64 v2
 v8 = iadd v6,v7
 store v7,v1
 store v8,v2
 v9 = iadd v4,v8
 jump block1(v9)
block3:
 return v4
}";
    let mut m = keel_ir::parse(source).unwrap();
    keel_opt::run_passes(&mut m, &["stack-promote", "phi-simplify", "dce"]).unwrap();
    keel_ir::verify_module(&m).unwrap();
    let f = &m.functions[0];
    let entry = f.entry_block().unwrap();
    let loads: Vec<_> = f
        .layout_insts()
        .filter(|&(_, i)| matches!(f.inst_data(i), D::Load { .. }))
        .map(|(b, _)| b)
        .collect();
    assert_eq!(loads, [entry, entry], "{m}");
}
