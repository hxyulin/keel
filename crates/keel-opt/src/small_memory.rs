//! Bounded expansion of ordinary memory intrinsics before register allocation.
use crate::ir_match::int_const;
use keel_ir::{
    BinaryOp, Block, ConvertOp, EntityRef, Function, InsertPoint, Inst, InstData, IntCC, Intrinsic,
    MemoryFlags, StackSlot, Type, Value, ValueDef, VectorType,
};

/// The limit inside the inlining rounds, where the inliner prices each
/// expanded copy.
pub(crate) const MAX_BYTES: i64 = 32;
/// The limit in tiers that do not inline. Balanced and Full measured no
/// gain from it.
pub(crate) const LATE_MAX_BYTES: i64 = 128;

/// Branch to `fast` when two accesses of type `ty` can cover exactly `bytes` bytes.
/// Returns the offset of the last chunk, which is valid only on that edge.
pub(crate) fn guard_two_chunks(
    f: &mut Function,
    gate: InsertPoint,
    bytes: Value,
    ty: Type,
    fast: Block,
    slow: Block,
) -> Value {
    let width = f
        .ins(gate)
        .iconst(Type::I64, i64::from(ty.bytes().unwrap()));
    let offset = f.ins(gate).isub(bytes, width);
    // The wrapped subtraction also rejects lengths below one chunk.
    let fits = f.ins(gate).icmp(IntCC::Ule, offset, width);
    f.ins(gate).brif(fits, fast, &[], slow, &[]);
    offset
}

/// The length of a memcpy, memmove or memset that [`run`] with this `limit`
/// replaces with loads and stores: a constant from 0 to `limit` bytes.
pub(crate) fn expanded_length(f: &Function, inst: Inst, limit: i64) -> Option<u64> {
    let InstData::Intrinsic { id, args } = f.inst_data(inst) else {
        return None;
    };
    if !matches!(
        id,
        Intrinsic::Memcpy | Intrinsic::Memmove | Intrinsic::Memset
    ) {
        return None;
    }
    let ValueDef::Result(length, _) = f.value_def(f.resolve(args[2])) else {
        return None;
    };
    match *f.inst_data(length) {
        // Negative/wrapping lengths are deliberately not interpreted as small.
        InstData::Iconst {
            ty: Type::I64,
            imm: size,
        } if (0..=limit).contains(&size) => Some(size as u64),
        _ => None,
    }
}

// Keep small copies involving fixed stack objects scalar so byte forwarding
// can reconstruct their fields and promotion can remove the objects.
fn stack_address(f: &Function, mut value: Value) -> bool {
    loop {
        let ValueDef::Result(inst, _) = f.value_def(f.resolve(value)) else {
            return false;
        };
        match f.inst_data(inst) {
            InstData::StackAddr { .. } => return true,
            InstData::Binary {
                op: BinaryOp::Ptradd,
                args,
            } => value = args[0],
            _ => return false,
        }
    }
}

/// Expands memcpy, memmove and memset of at most `limit` bytes, and memcmp
/// equality tests of at most [`MAX_BYTES`].
pub fn run(f: &mut Function, limit: i64, scalar_only: bool) -> bool {
    // Expansion only replaces the intrinsic it visits.
    let work: Vec<_> = f
        .layout_insts()
        .filter(|&(_, i)| matches!(f.inst_data(i), InstData::Intrinsic { .. }))
        .map(|(_, i)| i)
        .collect();
    expand(f, work, limit, scalar_only, 8)
}

/// Find a bounded copy that initializes a whole fixed stack slot.
fn stack_initializer(f: &Function, inst: Inst) -> Option<StackSlot> {
    let InstData::Intrinsic {
        id: Intrinsic::Memcpy,
        args,
    } = f.inst_data(inst)
    else {
        return None;
    };
    let bytes = expanded_length(f, inst, LATE_MAX_BYTES)?;
    if bytes <= MAX_BYTES as u64 || f.inst_loc(inst).is_some() {
        return None;
    }
    let addr = crate::ir_match::def(f, args[0])?;
    let InstData::StackAddr { slot } = *f.inst_data(addr) else {
        return None;
    };
    (u64::from(f.stack_slot(slot).size) == bytes).then_some(slot)
}

/// Try one larger scalar copy after Size cleanup. Keep the expansion only
/// if the destination is no longer addressed and the memory operation count
/// falls. The forwarding and promotion passes prove the slot's privacy.
pub(crate) fn promote_stack_copy(f: &mut Function, context: &crate::OptimizationContext) -> bool {
    if f.attrs.preserve_memory_faults || f.debug_loc.is_some() || !f.debug_vars.is_empty() {
        return false;
    }
    let Some((inst, slot)) = f
        .layout_insts()
        .find_map(|(_, inst)| stack_initializer(f, inst).map(|slot| (inst, slot)))
    else {
        return false;
    };
    let memory_ops = |f: &Function| {
        f.layout_insts()
            .filter(|&(_, inst)| {
                matches!(
                    f.inst_data(inst),
                    InstData::Load { .. }
                        | InstData::Store { .. }
                        | InstData::Intrinsic {
                            id: Intrinsic::Memcpy,
                            ..
                        }
                )
            })
            .count()
    };
    let mut trial = crate::analysis::TrialGuard::clone_of(f);
    // A four-byte-aligned word array can forward I32 reads without
    // extracting halves from an I64 snapshot.
    let word = if f.stack_slot(slot).align == 4 { 4 } else { 8 };
    expand(&mut trial, [inst], LATE_MAX_BYTES, true, word);
    if !crate::STACK_FORWARD.run(&mut trial, context) {
        return false;
    }
    crate::stack_promote::run(&mut trial, context.layout);
    crate::instcombine::run(&mut trial);
    crate::dce::run(&mut trial);
    if trial.layout_insts().any(|(_, inst)| {
        matches!(trial.inst_data(inst), InstData::StackAddr { slot: used } if *used == slot)
    }) || memory_ops(&trial) >= memory_ops(f) {
        return false;
    }
    trial.commit(f);
    true
}

fn expand(
    f: &mut Function,
    work: impl IntoIterator<Item = Inst>,
    limit: i64,
    scalar_only: bool,
    scalar_word: i64,
) -> bool {
    let mut changed = false;
    let mut equality = None;
    for at in work {
        let InstData::Intrinsic { id, args } = f.inst_data(at) else {
            continue;
        };
        // Intrinsic metadata is compiler-owned semantic provenance; never
        // recognize an ordinary call by its linker symbol.
        if *id == Intrinsic::Memcmp {
            let args = args.clone();
            changed |= expand_memcmp_equality(f, at, &args, &mut equality);
            continue;
        }
        let (id, args) = (*id, args.clone());
        // The operations require valid ranges. Keep that contract after
        // expansion so that later passes can combine the exact accesses.
        let flags = MemoryFlags {
            trap_ub: !f.attrs.preserve_memory_faults,
            ..MemoryFlags::default()
        };
        let Some(size) = expanded_length(f, at, limit) else {
            continue;
        };
        let size = size as i64;
        let mut chunks = Vec::new();
        let mut offset = 0;
        // Each operation is expanded alone: never combine neighboring copies
        // (LZ4 uses successive 8-byte copies to propagate overlapping
        // matches). Within one operation, 16-byte chunks and then exact
        // scalar chunks cover [0, size). Every source chunk is loaded before
        // any store, so memmove holds for either overlap direction.
        // stack-forward and stack-promote see through scalar stores only, so
        // memset stays scalar, and memmove too while its snapshot fits in
        // four registers.
        let vectors = !scalar_only
            && match id {
                Intrinsic::Memcpy => {
                    size > MAX_BYTES || !(stack_address(f, args[0]) || stack_address(f, args[1]))
                }
                Intrinsic::Memmove => size > MAX_BYTES,
                _ => false,
            };
        while vectors && offset + 16 <= size {
            let addr = address(f, at, args[1], offset);
            let value = emit(
                f,
                at,
                InstData::Load {
                    ty: Type::Vector(VectorType::I8x16),
                    addr,
                    flags,
                },
            );
            chunks.push((offset, value));
            offset += 16;
        }
        for (width, ty) in [
            (8, Type::I64),
            (4, Type::I32),
            (2, Type::I16),
            (1, Type::I8),
        ] {
            if width > scalar_word {
                continue;
            }
            let mut fill = None;
            while offset + width <= size {
                let value = if id == Intrinsic::Memset {
                    *fill.get_or_insert_with(|| {
                        if ty == Type::I8 {
                            args[1]
                        } else {
                            let byte = emit(
                                f,
                                at,
                                InstData::Convert {
                                    op: ConvertOp::Uext,
                                    ty,
                                    arg: args[1],
                                },
                            );
                            let repeat = emit(
                                f,
                                at,
                                InstData::iconst(ty, ((u64::MAX / 255) >> (64 - width * 8)) as i64),
                            );
                            emit(
                                f,
                                at,
                                InstData::Binary {
                                    op: BinaryOp::Imul,
                                    args: [byte, repeat],
                                },
                            )
                        }
                    })
                } else {
                    let addr = address(f, at, args[1], offset);
                    emit(f, at, InstData::Load { ty, addr, flags })
                };
                chunks.push((offset, value));
                offset += width;
            }
        }
        // Snapshot every source chunk before ANY destination write: memmove
        // must work for either overlap direction, including sub-chunk overlap.
        for (offset, value) in chunks {
            let addr = address(f, at, args[0], offset);
            insert(f, at, InstData::Store { value, addr, flags });
        }
        // Leave operand producers in place, including zero-length side effects.
        f.remove_inst(at);
        changed = true;
    }
    changed
}

fn insert(f: &mut Function, at: Inst, data: InstData) -> Inst {
    let loc = f.inst_loc(at);
    f.ins(InsertPoint::Before(at)).loc(loc).build(data)
}

fn emit(f: &mut Function, at: Inst, data: InstData) -> Value {
    let i = insert(f, at, data);
    f.first_result(i)
}

fn address(f: &mut Function, at: Inst, base: Value, offset: i64) -> Value {
    if offset == 0 {
        base
    } else {
        let offset = emit(f, at, InstData::iconst(Type::I64, offset));
        emit(
            f,
            at,
            InstData::Binary {
                op: BinaryOp::Ptradd,
                args: [base, offset],
            },
        )
    }
}

/// For each value, whether every use observes only zero/nonzero, or `None`
/// when nothing uses it.
type EqualityUses = Vec<Option<bool>>;

fn equality_uses(f: &Function) -> EqualityUses {
    let mut uses = vec![None; f.num_values()];
    for (_, i) in f.layout_insts() {
        let data = f.inst_data(i);
        data.for_each_operand(|v| {
            let v = f.resolve(v);
            let equality_only = match data {
                InstData::Icmp {
                    cond: IntCC::Eq | IntCC::Ne,
                    args,
                } => {
                    (f.resolve(args[0]) == v && int_const(f, args[1]) == Some(0))
                        || (f.resolve(args[1]) == v && int_const(f, args[0]) == Some(0))
                }
                InstData::Brif { cond, dests } => {
                    f.resolve(*cond) == v
                        && dests
                            .iter()
                            .flat_map(|dest| &dest.args)
                            .all(|&arg| f.resolve(arg) != v)
                }
                _ => false,
            };
            let all = uses[v.index()].get_or_insert(true);
            *all &= equality_only;
        });
    }
    uses
}

/// Expand only a semantically proven memcmp whose complete use set observes
/// zero/nonzero. The caller supplies builtin provenance, never a symbol match.
/// An expansion adds no use of another memcmp's result, so `uses` serves all
/// the expansions of one run.
fn expand_memcmp_equality(
    f: &mut Function,
    at: Inst,
    args: &[Value],
    uses: &mut Option<EqualityUses>,
) -> bool {
    let Some(&result) = f.inst_results(at).first() else {
        return false;
    };
    if args.len() != 3 || f.value_type(result) != Type::I32 {
        return false;
    }
    let Some(size) = int_const(f, args[2]) else {
        return false;
    };
    if !(0..=MAX_BYTES).contains(&size) {
        return false;
    }
    if uses.get_or_insert_with(|| equality_uses(f))[result.index()] != Some(true) {
        return false;
    }
    // Keep loads at the original operation, including across intervening
    // writes/calls. Exact nonoverlapping chunks cover [0,size) on each side.
    let mut unequal = emit(f, at, InstData::iconst(Type::I8, 0));
    let mut offset = 0;
    for (width, ty) in [
        (8, Type::I64),
        (4, Type::I32),
        (2, Type::I16),
        (1, Type::I8),
    ] {
        while offset + width <= size {
            let mut values = Vec::new();
            for base in &args[..2] {
                let addr = address(f, at, *base, offset);
                values.push(emit(
                    f,
                    at,
                    InstData::Load {
                        ty,
                        addr,
                        flags: MemoryFlags::default(),
                    },
                ));
            }
            let differs = emit(
                f,
                at,
                InstData::Icmp {
                    cond: IntCC::Ne,
                    args: [values[0], values[1]],
                },
            );
            unequal = emit(
                f,
                at,
                InstData::Binary {
                    op: BinaryOp::Or,
                    args: [unequal, differs],
                },
            );
            offset += width;
        }
    }
    let replacement = emit(
        f,
        at,
        InstData::Convert {
            op: ConvertOp::Uext,
            ty: Type::I32,
            arg: unequal,
        },
    );
    // Only zero/nonzero is observed, so 0/1 is sufficient; no ordering or
    // magnitude of a lexicographic memcmp result is exposed.
    f.replace_all_uses(result, replacement);
    f.remove_inst(at);
    true
}

#[cfg(test)]
mod memcmp_tests {
    use super::*;

    fn candidate(length: &str, consumers: &str) -> keel_ir::Module {
        keel_ir::parse(&format!("decl @proven_builtin(ptr, ptr, i64) -> i32\nfunc @f(ptr, ptr, i64) -> i8 {{\nblock0(v0: ptr, v1: ptr, v2: i64):\n{length}\nv4 = call @proven_builtin(v0, v1, v3)\nv5 = iconst.i32 0\n{consumers}\n}}" )).unwrap()
    }

    fn apply(m: &mut keel_ir::Module) -> bool {
        let f = &mut m.functions[0];
        let (at, args) = f
            .layout_insts()
            .find_map(|(_, i)| match f.inst_data(i) {
                InstData::Call { args, .. } => Some((i, args.clone())),
                _ => None,
            })
            .unwrap();
        expand_memcmp_equality(f, at, &args, &mut None)
    }

    #[test]
    fn exact_ranges_for_all_sizes_and_equality_directions() {
        for size in 0..=32 {
            for cmp in ["eq v4, v5", "ne v4, v5", "eq v5, v4", "ne v5, v4"] {
                let mut m = candidate(
                    &format!("v3 = iconst.i64 {size}"),
                    &format!("v6 = icmp.{cmp}\nreturn v6"),
                );
                assert!(apply(&mut m));
                keel_ir::verify_module(&m).unwrap();
                let f = &m.functions[0];
                let mut ranges = [Vec::new(), Vec::new()];
                for (_, i) in f.layout_insts() {
                    if let InstData::Load { ty, addr, flags } = f.inst_data(i) {
                        assert_eq!(*flags, MemoryFlags::default());
                        let mut base = *addr;
                        let mut offset = 0;
                        if let ValueDef::Result(ai, _) = f.value_def(base)
                            && let InstData::Binary {
                                op: BinaryOp::Ptradd,
                                args,
                            } = f.inst_data(ai)
                        {
                            base = args[0];
                            offset = int_const(f, args[1]).unwrap();
                        }
                        let side = if base == f.block_params(f.entry_block().unwrap())[0] {
                            0
                        } else {
                            1
                        };
                        ranges[side].extend(offset..offset + i64::from(ty.bytes().unwrap()));
                    }
                }
                assert_eq!(ranges[0], (0..size).collect::<Vec<_>>());
                assert_eq!(ranges[1], ranges[0]);
            }
        }
    }

    #[test]
    fn rejects_nonzero_ordering_general_and_mixed_users() {
        for consumers in [
            "v6 = icmp.slt v4, v5\nreturn v6",
            "v7 = iconst.i32 1\nv6 = icmp.eq v4, v7\nreturn v6",
            "v6 = icmp.eq v4, v5\nv7 = iadd v4, v5\nreturn v6",
            "v6 = trunc.i8 v4\nreturn v6",
        ] {
            let mut m = candidate("v3 = iconst.i64 16", consumers);
            let before = m.to_string();
            assert!(!apply(&mut m));
            assert_eq!(m.to_string(), before);
        }
        for size in ["33", "-1", "-9223372036854775808"] {
            let mut m = candidate(
                &format!("v3 = iconst.i64 {size}"),
                "v6 = icmp.eq v4, v5\nreturn v6",
            );
            assert!(!apply(&mut m));
        }
    }

    #[test]
    fn branch_condition_can_expand_but_forwarded_result_cannot() {
        let length = "v3 = iconst.i64 16";
        let mut condition = candidate(
            length,
            "brif v4, block1, block2\nblock1:\nv6 = iconst.i8 1\nreturn v6\nblock2:\nv7 = iconst.i8 0\nreturn v7",
        );
        assert!(apply(&mut condition));
        keel_ir::verify_module(&condition).unwrap();

        let mut forwarded = candidate(
            length,
            "brif v4, block1(v4), block2\nblock1(v6: i32):\nv7 = trunc.i8 v6\nreturn v7\nblock2:\nv8 = iconst.i8 0\nreturn v8",
        );
        assert!(!apply(&mut forwarded));
    }

    #[test]
    fn multiple_equality_users_keep_operation_location_and_effects() {
        let mut m = candidate(
            "v3 = iconst.i64 16",
            "v6 = icmp.eq v4, v5\nv7 = icmp.ne v5, v4\nv8 = or v6, v7\nreturn v8",
        );
        let loc = keel_ir::SourceLoc {
            file: m.add_file("memcmp.c"),
            line: 23,
            col: 7,
            scope: None,
        };
        let old: Vec<_> = m.functions[0].layout_insts().map(|(_, i)| i).collect();
        let at = old
            .iter()
            .copied()
            .find(|i| matches!(m.functions[0].inst_data(*i), InstData::Call { .. }))
            .unwrap();
        m.functions[0].set_inst_loc(at, Some(loc));
        assert!(apply(&mut m));
        keel_ir::verify_module(&m).unwrap();
        for (_, i) in m.functions[0]
            .layout_insts()
            .filter(|(_, i)| !old.contains(i))
        {
            assert_eq!(m.functions[0].inst_loc(i), Some(loc));
        }
        let mut variable = candidate("v3 = iadd v2, v2", "v6 = icmp.eq v4, v5\nreturn v6");
        assert!(!apply(&mut variable));
    }

    #[test]
    fn arbitrary_symbol_calls_are_not_builtin_provenance() {
        let m = candidate("v3 = iconst.i64 16", "v6 = icmp.eq v4, v5\nreturn v6");
        let mut m = keel_ir::parse(&m.to_string().replace("proven_builtin", "memcmp")).unwrap();
        let before = m.to_string();
        assert!(!run(&mut m.functions[0], LATE_MAX_BYTES, false));
        assert_eq!(m.to_string(), before);
    }
}
