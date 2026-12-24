use keel_ir::{EntityRef, InstData, MemoryFlags, Module, Type};

#[test]
fn guarded_memcmp_keeps_the_first_byte_difference_and_exact_width() {
    use keel_ir_interp::{Interpreter, Outcome, Val};
    use keel_opt::VectorTarget::{Aarch64Neon, Portable, X86Sse2};

    let source = "func @cmp(ptr, ptr, i32) -> i32 {
block0(v0:ptr, v1:ptr, v2:i32):
    v3 = iconst.i32 7
    v4 = isub v2, v3
    v5 = iconst.i32 2
    v6 = sdiv v4, v5
    v7 = sext.i64 v6
    v8 = intrinsic memcmp(v0, v1, v7)
    return v8
}";
    let pass = ["short-memcmp"];
    let original = keel_ir::parse(source).unwrap();
    for (target, blocks) in [(Aarch64Neon, 4), (X86Sse2, 5)] {
        let mut optimized = original.clone();
        keel_opt::run_passes_for_target(&mut optimized, &pass, target).unwrap();
        keel_ir::verify_module(&optimized).unwrap();
        let function = &optimized.functions[0];
        assert_eq!(function.blocks().count(), blocks);

        for length in [0, 3, 4, 5, 6, 7, 8, 9] {
            for mismatch in 0..=length {
                let mut interpreter = Interpreter::for_function(function);
                let mut low = vec![0x20; length + 1];
                let mut high = low.clone();
                if mismatch < length {
                    high[mismatch + 1] = 0xf1;
                    low[mismatch + 1] = 0x03;
                    if let Some(last) = high.get_mut(mismatch + 2) {
                        *last = 0x11;
                    }
                }
                let a = interpreter.memory_mut().alloc_bytes(&low, 1) + 1;
                let b = interpreter.memory_mut().alloc_bytes(&high, 1) + 1;
                let encoded = (2 * length + 7) as u32;
                let order = if mismatch == length { 0 } else { -1 };
                for (lhs, rhs, expected) in [(a, b, order), (b, a, -order)] {
                    let status =
                        interpreter.call("cmp", &[Val::Ptr(lhs), Val::Ptr(rhs), Val::I32(encoded)]);
                    assert!(
                        matches!(status, Outcome::Return(values) if matches!(values[..], [Val::I32(v)] if (v as i32).signum() == expected))
                    );
                }
            }
        }

        let guarded = optimized.to_string();
        keel_opt::run_passes_for_target(&mut optimized, &pass, target).unwrap();
        assert_eq!(optimized.to_string(), guarded);
    }
    let mut portable = original.clone();
    keel_opt::run_passes_for_target(&mut portable, &pass, Portable).unwrap();
    assert_eq!(portable.to_string(), original.to_string());
}

#[test]
fn short_record_copies_keep_the_original_fallback_and_copy_order() {
    use keel_ir_interp::{Interpreter, Outcome, Val};
    use keel_opt::VectorTarget::{Aarch64Neon, Portable, X86Sse2};
    use std::fmt::Write as _;

    let cases = (2..129)
        .map(|block| format!("{block}: block{block}"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut source = format!(
        "func @f(ptr, ptr, ptr, i32, i8) {{
block0(v0:ptr, v1:ptr, v2:ptr, v3:i32, v4:i8):
    switch v3, block1, [{cases}]
block1:
    v5 = sext.i64 v3
    v6 = iconst.i64 4
    v7 = shl v5, v6
    intrinsic memcpy(v1, v0, v7)
    v8 = uext.i64 v4
    v9 = iconst.i64 3
    v10 = shl v8, v9
    intrinsic memcpy(v2, v1, v10)
    return
"
    );
    // The switch keeps the fixture above the large-function threshold.
    for block in 2..129 {
        writeln!(source, "block{block}:\n    jump block1").unwrap();
    }
    source.push_str("}\n");

    let pass = ["short-record-copies"];
    let original = keel_ir::parse(&source).unwrap();
    let mut optimized = original.clone();
    keel_opt::run_passes_for_target(&mut optimized, &pass, X86Sse2).unwrap();
    keel_ir::verify_module(&optimized).unwrap();
    let f = &optimized.functions[0];
    assert_eq!(
        f.blocks().count(),
        original.functions[0].blocks().count() + 5
    );
    assert!(f.layout_insts().any(|(_, inst)| {
        matches!(f.inst_data(inst), InstData::Load { ty, flags, .. } if bytes(*ty) == 16 && flags.trap_ub)
    }));

    const REGION: usize = 2048;
    let initial: Vec<_> = (0..3 * REGION)
        .map(|i| ((i * 17 + i / REGION) % 251) as u8)
        .collect();
    for records in [0, 1, 2] {
        for words in [0, 1, 255] {
            let mut interpreter = Interpreter::for_function(f);
            let base = interpreter.memory_mut().alloc_bytes(&initial, 1);
            let status = interpreter.call(
                "f",
                &[
                    Val::Ptr(base + 1),
                    Val::Ptr(base + REGION as u64 + 1),
                    Val::Ptr(base + 2 * REGION as u64 + 1),
                    Val::I32(records),
                    Val::I8(words),
                ],
            );
            assert!(matches!(status, Outcome::Return(_)), "{status:?}");
            let mut expected = initial.clone();
            expected.copy_within(1..1 + records as usize * 16, REGION + 1);
            expected.copy_within(REGION + 1..REGION + 1 + words as usize * 8, 2 * REGION + 1);
            assert_eq!(
                interpreter
                    .memory()
                    .read(base, expected.len() as u64)
                    .unwrap(),
                expected
            );
        }
    }

    let before = optimized.to_string();
    keel_opt::run_passes_for_target(&mut optimized, &pass, X86Sse2).unwrap();
    assert_eq!(optimized.to_string(), before);
    let mut arm = original.clone();
    keel_opt::run_passes_for_target(&mut arm, &pass, Aarch64Neon).unwrap();
    keel_ir::verify_module(&arm).unwrap();
    assert_eq!(arm.to_string(), before);
    let mut portable = original.clone();
    keel_opt::run_passes_for_target(&mut portable, &pass, Portable).unwrap();
    assert_eq!(portable.to_string(), original.to_string());
    let mut ordinary = keel_ir::parse(&source.replace(
        "intrinsic memcpy(v2, v1, v10)",
        "intrinsic memmove(v2, v1, v10)",
    ))
    .unwrap();
    let before = ordinary.to_string();
    keel_opt::run_passes_for_target(&mut ordinary, &pass, X86Sse2).unwrap();
    assert_eq!(ordinary.to_string(), before);
}

#[test]
fn short_buffer_copy_preserves_bytes_and_only_copies_the_requested_range() {
    use keel_ir_interp::{Interpreter, Outcome, Val};
    use keel_opt::VectorTarget::{Aarch64Neon, X86Sse2};
    use std::fmt::Write as _;

    let cases = (2..128)
        .map(|b| format!("{b}: block{b}"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut source = format!(
        "func @copy(ptr, ptr, i32) local {{
block0(v0: ptr, v1: ptr, v2: i32):
    switch v2, block1, [{cases}]
block1:
    v3 = iconst.i64 8
    v4 = iconst.i64 16
    v5 = ptradd v0, v3
    v6 = ptradd v1, v3
    v7 = ptradd v0, v4
    v8 = load.ptr v5
    v9 = load.ptr v6
    v10 = load.i32 v7
    v11 = sext.i64 v10
    intrinsic memcpy(v9, v8, v11)
    return
"
    );
    for block in 2..128 {
        writeln!(source, "block{block}:\n    jump block1").unwrap();
    }
    source.push_str("}\n");
    let run = |text: &str, target| {
        let mut module = keel_ir::parse(text).unwrap();
        keel_opt::run_passes_for_target(&mut module, &["short-record-copies"], target).unwrap();
        keel_ir::verify_module(&module).unwrap();
        module
    };
    let original = keel_ir::parse(&source).unwrap();
    let optimized = run(&source, Aarch64Neon);
    let function = &optimized.functions[0];
    assert_eq!(function.blocks().count(), 131);
    let mut repeated = optimized.clone();
    keel_opt::run_passes_for_target(&mut repeated, &["short-record-copies"], Aarch64Neon).unwrap();
    assert_eq!(repeated.to_string(), optimized.to_string());
    assert_eq!(run(&source, X86Sse2).to_string(), original.to_string());

    for text in [
        source.replace("load.i32 v7", "load.i32 volatile v7"),
        source.replace("ptradd v0, v4", "ptradd v1, v4"),
        source.replace("intrinsic memcpy", "intrinsic memmove"),
    ] {
        assert_eq!(
            run(&text, Aarch64Neon).to_string(),
            keel_ir::parse(&text).unwrap().to_string()
        );
    }

    for length in [0usize, 3, 4, 5, 6, 7, 8, 9] {
        let mut interpreter = Interpreter::for_function(function);
        let input: Vec<_> = (0..length).map(|i| (192 + 7 * i) as u8).collect();
        let mut unaligned_input = vec![0xa5];
        unaligned_input.extend_from_slice(&input);
        let src = interpreter.memory_mut().alloc_bytes(&unaligned_input, 4) + 1;
        let dst = interpreter.memory_mut().alloc_bytes(&[0xa5; 12], 4);

        let mut source_record = [0; 20];
        source_record[8..16].copy_from_slice(&src.to_le_bytes());
        source_record[16..20].copy_from_slice(&(length as u32).to_le_bytes());
        let source_record = interpreter.memory_mut().alloc_bytes(&source_record, 8);
        let mut destination_record = [0; 16];
        destination_record[8..16].copy_from_slice(&(dst + 1).to_le_bytes());
        let destination_record = interpreter.memory_mut().alloc_bytes(&destination_record, 8);
        let args = [
            Val::Ptr(source_record),
            Val::Ptr(destination_record),
            Val::I32(0),
        ];
        let status = interpreter.call("copy", &args);
        assert!(matches!(status, Outcome::Return(_)), "{status:?}");
        let mut expected = [0xa5; 12];
        expected[1..1 + length].copy_from_slice(&input);
        assert_eq!(interpreter.memory().read(dst, 12).unwrap(), expected);
    }
}

fn load_widths(f: &keel_ir::Function) -> Vec<usize> {
    f.layout_insts()
        .filter_map(|(_, inst)| match f.inst_data(inst) {
            InstData::Load { ty, .. } => Some(bytes(*ty)),
            _ => None,
        })
        .collect()
}

#[test]
fn byte_shift_snapshots_both_words_before_writing() {
    use keel_ir_interp::{Interpreter, Outcome, Val};
    use keel_opt::VectorTarget::{Aarch64Neon, X86Sse2};

    let source = "func @shift(ptr, i64) {
block0(v0: ptr, v1: i64):
    v2 = iconst.i64 1
    v3 = ptradd v0, v2
    intrinsic memmove(v0, v3, v1)
    return
}";
    let pass = ["short-record-copies"];
    for (offset, swap) in [(1, false), (1, true), (-2, false), (7, true)] {
        let mut text = source.replace("iconst.i64 1", &format!("iconst.i64 {offset}"));
        if swap {
            text = text.replace("memmove(v0, v3", "memmove(v3, v0");
        }
        let mut module = keel_ir::parse(&text).unwrap();
        let before = module.to_string();
        keel_opt::run_passes_for_target(&mut module, &pass, X86Sse2).unwrap();
        assert_eq!(module.to_string(), before);
        keel_opt::run_passes_for_target(&mut module, &pass, Aarch64Neon).unwrap();
        keel_ir::verify_module(&module).unwrap();
        let f = &module.functions[0];
        assert_eq!(load_widths(f), [4, 4, 2, 2, 1], "{text}");
        for len in [0usize, 1, 2, 3, 4, 5, 7, 8, 9] {
            let mut vm = Interpreter::for_function(f);
            let arg = 1 + (-offset).max(0) as usize;
            let other = 1 + offset.max(0) as usize;
            let (src, dst) = if swap { (arg, other) } else { (other, arg) };
            let mut expected: Vec<_> = (0..(len + src.max(dst)) as u8).collect();
            let base = vm.memory_mut().alloc_bytes(&expected, 1);
            let result = vm.call(
                "shift",
                &[Val::Ptr(base + arg as u64), Val::I64(len as u64)],
            );
            assert!(matches!(result, Outcome::Return(_)), "{result:?}");
            expected.copy_within(src..src + len, dst);
            assert_eq!(
                vm.memory().read(base, expected.len() as u64).unwrap(),
                expected
            );
        }
        let once = module.to_string();
        keel_opt::run_passes_for_target(&mut module, &pass, Aarch64Neon).unwrap();
        assert_eq!(module.to_string(), once);
    }

    for offset in [0, 8, -8, i64::MIN] {
        let mut other =
            keel_ir::parse(&source.replace("iconst.i64 1", &format!("iconst.i64 {offset}")))
                .unwrap();
        let before = other.to_string();
        keel_opt::run_passes_for_target(&mut other, &pass, Aarch64Neon).unwrap();
        assert_eq!(other.to_string(), before);
    }
}

#[test]
fn bounded_moves_use_the_callers_guard() {
    use keel_ir_interp::{Interpreter, Outcome, Val};
    use keel_opt::VectorTarget::Aarch64Neon;

    let source = "func @slide(ptr, i64) {
entry(v0: ptr, v1: i64):
    v2 = iconst.i64 1
    v3 = ptradd v0, v2
    v4 = iconst.i64 -4
    v5 = iadd v1, v4
    v6 = iconst.i64 4
    v7 = icmp.ugt v5, v6
    brif v7, exit, copy
copy:
    intrinsic memmove(v3, v0, v1)
    jump exit
exit:
    return
}";
    let run = |text: &str| {
        let mut module = keel_ir::parse(text).unwrap();
        keel_opt::run_passes_for_target(&mut module, &["short-record-copies"], Aarch64Neon)
            .unwrap();
        keel_ir::verify_module(&module).unwrap();
        module
    };
    for (low, high, widths) in [
        (4, 8, &[4, 4][..]),
        (0, 8, &[4, 4, 2, 2, 1]),
        (0, 3, &[2, 2, 1]),
    ] {
        let text = source
            .replace("iconst.i64 -4", &format!("iconst.i64 {}", -low))
            .replace(
                "v6 = iconst.i64 4",
                &format!("v6 = iconst.i64 {}", high - low),
            );
        let after = run(&text);
        let f = &after.functions[0];
        if low == 4 {
            assert_eq!(f.blocks().count(), 3);
        }
        assert_eq!(load_widths(f), widths);
        assert!(!after.to_string().contains("memmove"));
        for len in [0, 1, 2, 3, 4, 5, 7, 8, 9, u64::MAX] {
            let mut vm = Interpreter::for_function(f);
            let mut expected: Vec<_> = (0..9u8).collect();
            let base = vm.memory_mut().alloc_bytes(&expected, 1);
            let result = vm.call("slide", &[Val::Ptr(base), Val::I64(len)]);
            assert!(matches!(result, Outcome::Return(_)), "{result:?}");
            if (low as u64..=high as u64).contains(&len) {
                expected.copy_within(..len as usize, 1);
            }
            assert_eq!(vm.memory().read(base, 9).unwrap(), expected);
        }
    }
    for other in [
        source.replace("iconst.i64 -4", "iconst.i64 1"),
        source.replace("brif v7, exit, copy", "brif v7, copy, copy"),
        source.replace("iconst.i64 4", "iconst.i64 5"),
    ] {
        assert!(run(&other).to_string().contains("memmove"), "{other}");
    }
}

#[test]
fn long_moves_skip_short_guards_and_bounded_copies_need_no_branch() {
    use keel_opt::VectorTarget::Aarch64Neon;
    let source = "func @copy(ptr, ptr, i64) {
entry(v0: ptr, v1: ptr, v2: i64):
    v3 = iconst.i64 7
    v4 = and v2, v3
    v5 = iconst.i64 8
    v6 = iadd v4, v5
    intrinsic memcpy(v0, v1, v6)
    v7 = icmp.ugt v2, v5
    brif v7, shift, exit
shift:
    v8 = iconst.i64 1
    v9 = ptradd v0, v8
    intrinsic memmove(v9, v0, v2)
    jump exit
exit:
    return
}";
    let mut module = keel_ir::parse(source).unwrap();
    keel_opt::run_passes_for_target(&mut module, &["short-record-copies"], Aarch64Neon).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let f = &module.functions[0];
    assert_eq!(f.blocks().count(), 3);
    assert_eq!(load_widths(f), [8, 8]);
    assert!(!module.to_string().contains("memcpy"));
    assert!(module.to_string().contains("memmove"));
}

#[test]
fn scaled_shifts_only_test_possible_lengths() {
    use keel_opt::VectorTarget::Aarch64Neon;

    for (scale, widths) in [(1, &[4, 4, 2][..]), (2, &[4, 4]), (3, &[8]), (4, &[])] {
        let mut module = keel_ir::parse(&format!(
            "func @shift(ptr, i32) {{
block0(v0: ptr, v1: i32):
    v2 = iconst.i64 2
    v3 = ptradd v0, v2
    v4 = iconst.i32 {scale}
    v5 = shl v1, v4
    v6 = sext.i64 v5
    intrinsic memmove(v3, v0, v6)
    return
}}"
        ))
        .unwrap();
        keel_opt::run_passes_for_target(&mut module, &["short-record-copies"], Aarch64Neon)
            .unwrap();
        keel_ir::verify_module(&module).unwrap();
        assert_eq!(load_widths(&module.functions[0]), widths, "{module}");
    }
}

#[test]
fn stack_buffer_copies_write_exactly_the_requested_prefix() {
    use keel_ir_interp::{Interpreter, Outcome, Val};
    use keel_opt::VectorTarget::{Aarch64Neon, X86Sse2};

    let source = "func @send(ptr, ptr, i64) {
    ss0 = stack_slot 32, align 1
block0(v0: ptr, v1: ptr, v2: i64):
    v3 = stack_addr ss0
    v4 = iconst.i64 32
    intrinsic memcpy(v3, v0, v4)
    intrinsic memcpy(v1, v3, v2)
    return
}";
    let pass = ["short-record-copies"];
    let mut module = keel_ir::parse(source).unwrap();
    keel_opt::run_passes_for_target(&mut module, &pass, Aarch64Neon).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let f = &module.functions[0];
    assert_eq!(f.blocks().count(), 6);
    for width in [8, 16] {
        let loads = f.layout_insts().filter(|&(_, inst)| {
            matches!(f.inst_data(inst), InstData::Load { ty, .. } if bytes(*ty) == width)
        });
        assert_eq!(loads.count(), 2);
    }
    let input: Vec<_> = (0..32u8).collect();
    for len in [0, 7, 8, 9, 15, 16, 17, 23, 31, 32] {
        let mut vm = Interpreter::for_function(f);
        let src = vm.memory_mut().alloc_bytes(&input, 1);
        let mut expected = [0xa5; 34];
        let dst = vm.memory_mut().alloc_bytes(&expected, 1);
        let result = vm.call(
            "send",
            &[Val::Ptr(src), Val::Ptr(dst + 1), Val::I64(len as u64)],
        );
        assert!(matches!(result, Outcome::Return(_)), "{result:?}");
        expected[1..1 + len].copy_from_slice(&input[..len]);
        assert_eq!(vm.memory().read(dst, 34).unwrap(), expected);
    }
    let once = module.to_string();
    keel_opt::run_passes_for_target(&mut module, &pass, Aarch64Neon).unwrap();
    assert_eq!(module.to_string(), once);

    for (target, size, preserve) in [
        (X86Sse2, 32, false),
        (Aarch64Neon, 32, true),
        (Aarch64Neon, 15, false),
        (Aarch64Neon, 33, false),
    ] {
        let mut module = keel_ir::parse(&source.replace("32", &size.to_string())).unwrap();
        module.functions[0].attrs.preserve_memory_faults = preserve;
        let before = module.to_string();
        keel_opt::run_passes_for_target(&mut module, &pass, target).unwrap();
        assert_eq!(module.to_string(), before);
    }
}

#[test]
fn stack_buffer_accepts_incoming_copies_and_overlapping_moves() {
    use keel_ir_interp::{Interpreter, Outcome, Val};
    use keel_opt::VectorTarget::Aarch64Neon;

    let source = "func @slide(ptr, ptr, i64) {
    ss0 = stack_slot 32, align 1
block0(v0: ptr, v1: ptr, v2: i64):
    v3 = stack_addr ss0
    v4 = iconst.i64 8
    v5 = ptradd v3, v4
    v6 = iadd v2, v4
    intrinsic memcpy(v3, v0, v6)
    intrinsic memmove(v3, v5, v2)
    intrinsic memcpy(v1, v3, v2)
    return
}";
    let mut module = keel_ir::parse(source).unwrap();
    keel_opt::run_passes_for_target(&mut module, &["short-record-copies"], Aarch64Neon).unwrap();
    keel_ir::verify_module(&module).unwrap();
    let f = &module.functions[0];
    // The incoming copy and overlapping move use both sites in the budget.
    // The final copy still leads directly to the return.
    assert_eq!(f.blocks().count(), 11);
    let exit = f
        .layout_insts()
        .find(|&(_, i)| matches!(f.inst_data(i), InstData::Return { .. }))
        .unwrap()
        .0;
    assert!(matches!(
        f.inst_data(f.block_insts(exit)[0]),
        InstData::Intrinsic {
            id: keel_ir::Intrinsic::Memcpy,
            ..
        }
    ));
    let input: Vec<_> = (0..32u8).collect();
    for len in [0, 7, 8, 9, 15, 16, 17, 24] {
        let mut vm = Interpreter::for_function(f);
        let src = vm.memory_mut().alloc_bytes(&input[..len + 8], 1);
        let mut expected = [0xa5; 26];
        let dst = vm.memory_mut().alloc_bytes(&expected, 1);
        let result = vm.call(
            "slide",
            &[Val::Ptr(src), Val::Ptr(dst + 1), Val::I64(len as u64)],
        );
        assert!(matches!(result, Outcome::Return(_)), "{result:?}");
        expected[1..1 + len].copy_from_slice(&input[8..8 + len]);
        assert_eq!(vm.memory().read(dst, 26).unwrap(), expected);
    }
}

fn source(op: &str, length: &str) -> String {
    let second = if op == "memset" { "i8" } else { "ptr" };
    let length = if length == "variable" {
        String::new()
    } else {
        format!("v2 = iconst.i64 {length}")
    };
    let params = if length.is_empty() { ", i64" } else { "" };
    let block = if length.is_empty() { ", v2: i64" } else { "" };
    format!(
        "func @f(ptr, {second}{params}) {{\nblock0(v0: ptr, v1: {second}{block}):\n{length}\nintrinsic {op}(v0, v1, v2)\nreturn\n}}"
    )
}

fn expand(source: &str) -> Module {
    expand_with(source, "small-memory")
}

fn expand_with(source: &str, pass: &str) -> Module {
    let mut m = keel_ir::parse(source).unwrap();
    keel_ir::verify_module(&m).unwrap();
    keel_opt::run_passes(&mut m, &[pass]).unwrap();
    keel_ir::verify_module(&m).unwrap();
    assert!(
        !keel_opt::find_pass(pass)
            .unwrap()
            .run(&mut m.functions[0], &Default::default())
    );
    m
}

#[test]
fn all_small_lengths_have_exact_bounded_accesses_and_snapshot_order() {
    for (pass, limit) in [("small-memory", 32), ("memory-expand", 128)] {
        for op in ["memcpy", "memmove", "memset"] {
            for size in 0..=limit + 1 {
                check_expansion(pass, op, size, limit);
            }
        }
    }
}

fn check_expansion(pass: &str, op: &str, size: usize, limit: usize) {
    let m = expand_with(&source(op, &size.to_string()), pass);
    if size > limit {
        assert_eq!(
            m.to_string(),
            keel_ir::parse(&source(op, &size.to_string()))
                .unwrap()
                .to_string()
        );
        return;
    }
    let f = &m.functions[0];
    let mut read = 0;
    let mut written = 0;
    let mut stores = 0;
    let mut vector_loads = 0;
    let expected_flags = MemoryFlags {
        trap_ub: true,
        ..MemoryFlags::default()
    };
    for (_, i) in f.layout_insts() {
        match f.inst_data(i) {
            InstData::Load { ty, flags, .. } => {
                assert_eq!(stores, 0, "all loads must precede stores");
                assert_eq!(*flags, expected_flags);
                read += bytes(*ty);
                vector_loads += usize::from(ty.is_vector());
            }
            InstData::Store { value, flags, .. } => {
                assert_eq!(*flags, expected_flags);
                written += bytes(f.value_type(*value));
                stores += 1;
            }
            InstData::Intrinsic { .. } => panic!("intrinsic remains"),
            _ => {}
        }
    }
    let vectors = op == "memcpy" || op == "memmove" && size > 32;
    assert_eq!(vector_loads, if vectors { size / 16 } else { 0 });
    assert_eq!(written, size);
    assert_eq!(read, if op == "memset" { 0 } else { size });
    let stores_expected = if vectors {
        size / 16 + (size % 16).count_ones() as usize
    } else {
        size / 8 + (size % 8).count_ones() as usize
    };
    assert_eq!(stores, stores_expected);
    // A chunk is a load, a store and two addresses, plus memset's fills.
    assert!(f.layout_insts().count() <= 6 * stores + 16);
    assert_eq!(
        m.to_string(),
        expand_with(&source(op, &size.to_string()), pass).to_string()
    );
}

fn bytes(ty: Type) -> usize {
    match ty {
        Type::I8 => 1,
        Type::I16 => 2,
        Type::I32 => 4,
        Type::I64 => 8,
        Type::Vector(keel_ir::VectorType::I8x16) => 16,
        _ => panic!("unexpected type"),
    }
}

#[test]
fn successive_copies_preserve_overlap_propagation_boundaries() {
    // Offset eight is legal for each memcpy, but their combined 16-byte
    // ranges overlap. The second read must observe the first write.
    let input = "func @f(ptr) {
block0(v0: ptr):
v1 = iconst.i64 8
v2 = ptradd v0, v1
v3 = ptradd v2, v1
intrinsic memcpy(v2, v0, v1)
intrinsic memcpy(v3, v2, v1)
return
}";
    let m = expand(input);
    let f = &m.functions[0];
    let accesses: Vec<_> = f
        .layout_insts()
        .filter_map(|(_, i)| match f.inst_data(i) {
            InstData::Load { ty, .. } => Some((false, *ty)),
            InstData::Store { value, .. } => Some((true, f.value_type(*value))),
            _ => None,
        })
        .collect();
    assert_eq!(
        accesses,
        [
            (false, Type::I64),
            (true, Type::I64),
            (false, Type::I64),
            (true, Type::I64)
        ]
    );
}

#[test]
fn variable_large_negative_and_wrapping_lengths_are_unchanged() {
    for op in ["memcpy", "memmove", "memset"] {
        for length in [
            "variable",
            "33",
            "129",
            "4096",
            "9223372036854775807",
            "-1",
            "-9223372036854775808",
        ] {
            let input = source(op, length);
            let original = keel_ir::parse(&input).unwrap();
            assert_eq!(expand(&input).to_string(), original.to_string());
        }
    }
}

#[test]
fn zero_preserves_operand_producers() {
    let input = "decl @dest() -> ptr\ndecl @src() -> ptr\ndecl @effect()\nfunc @f() {\nblock0:\nv0 = call @dest()\nv1 = call @src()\ncall @effect()\nv2 = iconst.i64 0\nintrinsic memmove(v0, v1, v2)\nreturn\n}";
    let mut m = expand(input);
    keel_opt::run_passes(&mut m, &["dce"]).unwrap();
    assert_eq!(
        m.functions[0]
            .layout_insts()
            .filter(|(_, i)| matches!(m.functions[0].inst_data(*i), InstData::Call { .. }))
            .count(),
        3
    );
}

#[test]
fn every_generated_instruction_preserves_source_location() {
    for op in ["memcpy", "memmove"] {
        let mut m = keel_ir::parse(&source(op, "31")).unwrap();
        let loc = keel_ir::SourceLoc {
            file: keel_ir::SourceFile::new(0),
            line: 17,
            col: 4,
            scope: None,
        };
        let f = &mut m.functions[0];
        let at = f
            .layout_insts()
            .find(|(_, i)| matches!(f.inst_data(*i), InstData::Intrinsic { .. }))
            .unwrap()
            .1;
        f.set_inst_loc(at, Some(loc));
        let old: Vec<_> = f.layout_insts().map(|(_, i)| i).collect();
        keel_opt::run_passes(&mut m, &["small-memory"]).unwrap();
        let f = &m.functions[0];
        for (_, i) in f.layout_insts().filter(|(_, i)| !old.contains(i)) {
            assert_eq!(f.inst_loc(i), Some(loc));
        }
    }
}

/// Explicitly opt in after building the CLI; runs no nested cargo/build jobs.
/// KEEL_SMALL_MEMORY_BIN=/absolute/path/to/keel cargo test -p keel-opt
/// --test small_memory native_clang_differential -- --ignored
#[test]
#[ignore = "requires built KEEL_SMALL_MEMORY_BIN, native Clang and exclusive native lease"]
fn native_clang_differential() {
    use std::{fs, process::Command};
    let keel = std::env::var("KEEL_SMALL_MEMORY_BIN").expect("set KEEL_SMALL_MEMORY_BIN");
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target")
        .join(format!("small-memory-native-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let run = |cmd: &mut Command| {
        let output = cmd.output().unwrap();
        assert!(
            output.status.success(),
            "{cmd:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    };
    let mut implementation = String::new();
    let mut declarations = String::new();
    let mut checks = String::new();
    let mut guards = String::new();
    for n in 0..=129 {
        for (op, tag, arg) in [
            ("memcpy", "cpy", "s"),
            ("memmove", "mov", "s"),
            ("memset", "set", "fill"),
        ] {
            implementation.push_str(&format!("void k{tag}{n}(unsigned char *d, unsigned char *s, int fill) {{ __builtin_{op}(d,{arg},{n}); }}\n"));
            for prefix in ["k", "r"] {
                declarations.push_str(&format!(
                    "void {prefix}{tag}{n}(unsigned char*,unsigned char*,int);\n"
                ));
            }
            checks.push_str(&format!(
                "check(k{tag}{n},r{tag}{n},{n},{});\n",
                if tag == "cpy" {
                    0
                } else if tag == "mov" {
                    1
                } else {
                    2
                }
            ));
            guards.push_str(&format!(
                "guard(k{tag}{n},{n},{});\n",
                if tag == "set" { 1 } else { 0 }
            ));
        }
    }
    // Side effects in all zero-length argument positions and low-byte fill
    // truncation are exercised through the C frontend, not assumed by IR tests.
    implementation.push_str("void kchain(unsigned char *d,unsigned char *s,int fill){__builtin_memcpy(d,s,8);__builtin_memcpy(d+8,s+8,8);}");
    implementation.push_str("void kstripes(unsigned char *d,unsigned char *s,int fill){__builtin_memcpy(d,s,16);__builtin_memcpy(d+16,s+16,16);}");
    declarations.push_str("void kchain(unsigned char*,unsigned char*,int);void kstripes(unsigned char*,unsigned char*,int);\n");
    implementation.push_str("void kvariable(unsigned char *d,unsigned char *s,int fill,unsigned long n){__builtin_memmove(d,s,n);__builtin_memset(s,fill,n);__builtin_memcpy(d,s,n);}\n");
    declarations.push_str("void kvariable(unsigned char*,unsigned char*,int,unsigned long); void rvariable(unsigned char*,unsigned char*,int,unsigned long);\n");
    implementation.push_str("int count; unsigned char dummy[2]; unsigned char *dp(void){count=count*10+1;return dummy;} unsigned char *sp(void){count=count*10+2;return dummy+1;} unsigned long len(void){count=count*10+3;return 0;} int fl(void){count=count*10+2;return 511;} int zero(void){count=0;__builtin_memmove(dp(),sp(),len());if(count!=123)return 1;count=0;__builtin_memset(dp(),fl(),len());if(count!=123)return 2;count=0;__builtin_memcpy(dp(),sp(),len());if(count!=123)return 3;count=0;__builtin_memmove(dp(),sp(),0);if(count!=12)return 4;count=0;__builtin_memset(dp(),fl(),0);if(count!=12)return 5;count=0;__builtin_memcpy(dp(),sp(),0);return count!=12;}\n");
    fs::write(dir.join("impl.c"), &implementation).unwrap();
    let reference = implementation.replace("void k", "void r");
    // Only memory wrappers belong to the reference TU; side-effect helpers
    // belong to Keel and are independently checked by the driver.
    fs::write(
        dir.join("ref.c"),
        reference.split("int count;").next().unwrap(),
    )
    .unwrap();
    let driver = format!(
        r#"
#include <string.h>
#include <stdlib.h>
#include <sys/mman.h>
#include <unistd.h>
#include <sys/wait.h>
#include <signal.h>
{declarations}
int zero(void);
typedef void (*Fn)(unsigned char*,unsigned char*,int);
static void check(Fn k, Fn r, int n, int mode) {{
 unsigned char a[512],b[512],s[512],t[512];
 int fills[]={{0,1,127,128,255,256,257,511,-1,-257}};
 for(int da=0;da<8;da++) for(int sa=0;sa<8;sa++)
 for(int fi=0;fi<10;fi++) {{
  for(int i=0;i<512;i++) a[i]=b[i]=(unsigned char)(i*37+19),s[i]=t[i]=(unsigned char)(i*23+7);
  k(a+192+da,s+192+sa,fills[fi]);r(b+192+da,t+192+sa,fills[fi]);
  if(memcmp(a,b,512)||memcmp(s,t,512))abort();
 }}
 if(mode==1) for(int delta=-130;delta<=130;delta++) for(int sa=0;sa<8;sa++) {{
  for(int i=0;i<512;i++) a[i]=b[i]=(unsigned char)(i*37+19);
  k(a+192+sa+delta,a+192+sa,0);r(b+192+sa+delta,b+192+sa,0);
  if(memcmp(a,b,512))abort();
 }}
 (void)n;
}}
static unsigned char *area(long p) {{
 unsigned char *a=mmap(0,(size_t)p*3,PROT_NONE,MAP_PRIVATE|MAP_ANON,-1,0);
 if(a==MAP_FAILED||mprotect(a+p,(size_t)p,PROT_READ|PROT_WRITE))abort();
 memset(a+p,73,(size_t)p);return a;
}}
static void guard(Fn k,int n,int set) {{
 long p=sysconf(_SC_PAGESIZE);unsigned char *a=area(p),*b=area(p);
 // Place the EXACT source and destination extents next to protected pages,
 // independently at each end. For n=0 pointers remain within valid objects.
 for(int de=0;de<2;de++) for(int se=0;se<2;se++) {{
  unsigned char *d=a+p+(de?p-(n?n:1):0),*s=b+p+(se?p-(n?n:1):0);
  k(d,s,511);
  for(int i=0;i<n;i++)if(d[i]!=(set?255:73))abort();
 }}
 munmap(a,(size_t)p*3);munmap(b,(size_t)p*3);
}}
static void boundaries(void) {{
 unsigned char a[96],expect[96];
 for(int offset=8;offset<=32;offset++) {{
  for(int i=0;i<96;i++)a[i]=expect[i]=(unsigned char)(i*37+11);
  memcpy(expect+offset,expect,8);memcpy(expect+offset+8,expect+8,8);
  kchain(a+offset,a,0);if(memcmp(a,expect,96))abort();
 }}
 // Adjacent 16-byte operations may overlap each other, but each has
 // disjoint ranges at offsets >=16. Preserve their write/read order.
 for(int offset=16;offset<=32;offset++) {{
  for(int i=0;i<96;i++)a[i]=expect[i]=(unsigned char)(i*37+11);
  memcpy(expect+offset,expect,16);memcpy(expect+offset+16,expect+16,16);
  kstripes(a+offset,a,0);if(memcmp(a,expect,96))abort();
 }}
 // A fault in the second stripe must occur after the first stripe store.
 long p=sysconf(_SC_PAGESIZE);unsigned char *src=area(p);
 unsigned char *out=mmap(0,p,PROT_READ|PROT_WRITE,MAP_SHARED|MAP_ANON,-1,0);
 if(out==MAP_FAILED)abort();memset(out,0,p);
 pid_t child=fork();if(child<0)abort();
 if(!child){{kstripes(out,src+2*p-16,0);_exit(1);}}
 int status;if(waitpid(child,&status,0)!=child||!WIFSIGNALED(status))abort();
 if(WTERMSIG(status)!=SIGBUS&&WTERMSIG(status)!=SIGSEGV)abort();
 for(int i=0;i<32;i++)if(out[i]!=(i<16?73:0))abort();
 munmap(src,3*p);munmap(out,p);
}}
int main(void) {{
 boundaries();
 {checks} {guards}
 for(int n=0;n<=33;n++) {{
  unsigned char a[96],b[96],s[96],t[96];
  for(int i=0;i<96;i++)a[i]=b[i]=(unsigned char)i,s[i]=t[i]=(unsigned char)(i*13);
  kvariable(a+3,s+5,511,(unsigned long)n);rvariable(b+3,t+5,511,(unsigned long)n);
  if(memcmp(a,b,96)||memcmp(s,t,96))abort();
 }}
 return zero();
}}
"#
    );
    fs::write(dir.join("driver.c"), driver).unwrap();
    run(Command::new(&keel).current_dir(&dir).args([
        "cc",
        "-O",
        "-p",
        "canonicalize,instcombine,memory-expand,dce",
        "impl.c",
        "-o",
        "impl.s",
    ]));
    for optimization in ["-O0", "-O2"] {
        run(Command::new("clang").current_dir(&dir).args([
            optimization,
            "-fno-builtin",
            "-c",
            "ref.c",
            "-o",
            "ref.o",
        ]));
        run(Command::new("clang").current_dir(&dir).args([
            optimization,
            "-fno-builtin",
            "driver.c",
            "impl.s",
            "ref.o",
            "-o",
            "check",
        ]));
        run(&mut Command::new(dir.join("check")));
    }
    // Both backend smoke routes use the same explicit named pass.
    run(Command::new(&keel).current_dir(&dir).args([
        "cc",
        "-O",
        "-p",
        "canonicalize,instcombine,memory-expand,dce",
        "--target",
        "x86_64-unknown-linux-gnu",
        "impl.c",
        "-o",
        "x86.s",
    ]));
    // ELF can quote symbols and Mach-O prefixes C names with an underscore.
    // The 129-byte fallbacks elsewhere in the file may still call memcpy.
    for file in ["impl.s", "x86.s"] {
        let asm = fs::read_to_string(dir.join(file)).unwrap().replace('"', "");
        let (_, rest) = asm.split_once("kcpy16:").expect("16B copy wrapper label");
        let (body, _) = rest.split_once("kmov16:").expect("16B move wrapper label");
        for line in body.lines() {
            if matches!(
                line.split_whitespace().next(),
                Some("bl" | "b" | "call" | "jmp")
            ) {
                assert!(!line.contains("memcpy"), "{file}: {body}");
            }
        }
    }
    eprintln!("native evidence retained at {}", dir.display());
}

#[test]
fn tiers_expand_memory_by_their_inlining() {
    use keel_opt::{BALANCED_PIPELINE, DEFAULT_PIPELINE, OptimizationTier, SIZE_PIPELINE};
    assert_eq!(OptimizationTier::Full.pipeline(), DEFAULT_PIPELINE);
    assert_eq!(OptimizationTier::Balanced.pipeline(), BALANCED_PIPELINE);
    for (pipeline, small) in [
        (DEFAULT_PIPELINE, 3),
        (BALANCED_PIPELINE, 1),
        (SIZE_PIPELINE, 3),
    ] {
        let positions: Vec<_> = pipeline
            .iter()
            .enumerate()
            .filter_map(|(i, p)| (*p == "small-memory").then_some(i))
            .collect();
        assert_eq!(positions.len(), small);
        for (round, at) in positions.into_iter().enumerate() {
            let next = &pipeline[at + 1..];
            if pipeline == DEFAULT_PIPELINE && round == 0 {
                assert!(next.starts_with(&["constant-data", "stack-forward"]));
            } else {
                assert_eq!(next[0], "stack-forward");
            }
        }
        assert!(!pipeline.contains(&"memory-expand"));
    }
    assert!(!DEFAULT_PIPELINE.contains(&"memory-forward"));
    assert!(OptimizationTier::None.pipeline().is_empty());
    assert_eq!(
        OptimizationTier::Basic.pipeline(),
        &[
            "simplify-cfg",
            "canonicalize",
            "instcombine",
            "call-contracts",
            "simplify-cfg",
            "memory-expand",
            "stack-notrap",
            "dce",
        ]
    );
    for tier in [
        OptimizationTier::None,
        OptimizationTier::Fast,
        OptimizationTier::Basic,
        OptimizationTier::Balanced,
        OptimizationTier::Size,
        OptimizationTier::Full,
    ] {
        let limit = match tier {
            OptimizationTier::None => 0,
            OptimizationTier::Fast | OptimizationTier::Basic => 128,
            _ => 32,
        };
        for length in ["16", "32", "33", "128", "129", "variable"] {
            let mut module = keel_ir::parse(&source("memcpy", length)).unwrap();
            keel_opt::optimize_with_tier(&mut module, tier).unwrap();
            let retains = module.functions[0].layout_insts().any(|(_, i)| {
                matches!(module.functions[0].inst_data(i), InstData::Intrinsic { .. })
            });
            let expands = length.parse::<usize>().is_ok_and(|n| n <= limit);
            assert_eq!(retains, !expands, "{tier:?} {length}");
        }
    }
}

#[test]
fn copied_stack_struct_fields_leave_no_memory() {
    let source = "func @f(i64,i64) -> i64 {
 ss0 = stack_slot 16, align 8
 ss1 = stack_slot 16, align 8
block0(v0:i64,v1:i64):
 v2 = stack_addr ss0
 v3 = stack_addr ss1
 v4 = iconst.i64 8
 v5 = ptradd v2,v4
 store v0,v2
 store v1,v5
 v6 = iconst.i64 16
 intrinsic memcpy(v3,v2,v6)
 v7 = ptradd v3,v4
 v8 = load.i64 v3
 v9 = load.i64 v7
 v10 = iadd v8,v9
 return v10
}";
    let mut m = keel_ir::parse(source).unwrap();
    keel_opt::optimize_with_tier(&mut m, keel_opt::OptimizationTier::Full).unwrap();
    keel_ir::verify_module(&m).unwrap();
    assert!(
        !m.functions[0].layout_insts().any(|(_, i)| matches!(
            m.functions[0].inst_data(i),
            InstData::Load { .. } | InstData::Store { .. } | InstData::Intrinsic { .. }
        )),
        "{m}"
    );
}

#[test]
fn stack_notrap_requires_slot_alignment_and_aligned_offset() {
    for (slot_align, offset, access_align, expected_notrap) in [
        (4, 0, 8, false),
        (8, 4, 8, false),
        (8, 8, 8, true),
        (8, 4, 4, true),
    ] {
        let source = format!(
            "func @f(i64) -> i64 {{
    ss0 = stack_slot 16, align {slot_align}
block0(v0: i64):
    v1 = stack_addr ss0
    v2 = iconst.i64 {offset}
    v3 = ptradd v1, v2
    store align {access_align} v0, v3
    v4 = load.i64 align {access_align} v3
    return v4
}}"
        );
        let mut m = keel_ir::parse(&source).unwrap();
        keel_ir::verify_module(&m).unwrap();
        keel_opt::run_passes(&mut m, &["stack-notrap"]).unwrap();
        keel_ir::verify_module(&m).unwrap();
        let f = &m.functions[0];
        for (_, i) in f.layout_insts() {
            if let InstData::Load { flags, .. } | InstData::Store { flags, .. } = f.inst_data(i) {
                assert_eq!(
                    flags.notrap, expected_notrap,
                    "slot_align={slot_align}, offset={offset}, access_align={access_align}\n{m}"
                );
            }
        }
    }
}
