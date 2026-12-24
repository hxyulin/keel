//! Specialize short dynamic copies of records and byte buffers.
use crate::ir_match::{binary_args, def, int_const};
use crate::{OptimizationContext, VectorTarget, small_memory};
use keel_ir::{
    BinaryOp, ConvertOp, Function, InsertPoint, Inst, InstData, IntCC, Intrinsic, MemoryFlags,
    Type, Value, VectorType,
};

const VECTOR: Type = Type::Vector(VectorType::I8x16);
const MAX_COPIES: usize = 8;
const MAX_SITES_PER_BUFFER_KIND: usize = 2;

#[derive(Clone, Copy, PartialEq, Eq)]
enum CopyPath {
    Empty,
    Record,
    ProvenPair(Type),
    // Widest head/tail pairs first, then an optional single access.
    Buffer {
        pairs: &'static [Type],
        exact: Option<Type>,
        bounded: bool,
    },
}

struct CopySite {
    inst: Inst,
    args: [Value; 3],
    path: CopyPath,
}

pub(crate) fn run(f: &mut Function, context: &OptimizationContext) -> bool {
    if !matches!(
        context.target,
        VectorTarget::X86Sse2 | VectorTarget::Aarch64Neon
    ) {
        return false;
    }
    let mut copies = Vec::new();
    if f.num_blocks() >= 128 {
        record_copies(f, context, &mut copies);
    }
    if context.target == VectorTarget::Aarch64Neon && !f.attrs.preserve_memory_faults {
        buffer_copies(f, &mut copies);
    }
    if copies.is_empty() {
        return false;
    }
    for site in copies {
        specialize(f, site);
    }
    true
}

// Only specialize displacements small enough for the fast path to overlap.
fn short_shift(f: &Function, base: Value, shifted: Value) -> bool {
    binary_args(f, shifted, BinaryOp::Ptradd).is_some_and(|(_, [ptr, offset])| {
        ptr == f.resolve(base) && matches!(int_const(f, offset), Some(-7..=-1 | 1..=7))
    })
}

fn stack_buffer(f: &Function, ptr: Value) -> bool {
    def(f, ptr).is_some_and(|inst| {
        matches!(*f.inst_data(inst), InstData::StackAddr { slot }
            if (16..=32).contains(&f.stack_slot(slot).size))
    })
}

fn short_path(f: &Function, bytes: Value, upper: u64) -> Option<CopyPath> {
    // For even lengths, two is the only positive possibility below four.
    // Use one exact access for that case.
    let zero_bits = crate::instcombine::possible_bits(f, bytes).trailing_zeros();
    if zero_bits > 3 || upper < 1 << zero_bits {
        return None;
    }
    let (pairs, exact): (&'static [Type], _) = match zero_bits {
        0 => (&[Type::I32, Type::I16], Some(Type::I8)),
        1 => (&[Type::I32], Some(Type::I16)),
        2 => (&[Type::I32], None),
        _ => (&[], Some(Type::I64)),
    };
    let first = pairs.partition_point(|ty| u64::from(ty.bytes().unwrap()) > upper);
    Some(CopyPath::Buffer {
        pairs: &pairs[first..],
        exact,
        bounded: upper <= 8,
    })
}

fn buffer_copies(f: &Function, copies: &mut Vec<CopySite>) {
    let mut short = 0;
    let mut buffers = 0;
    let mut queries = 0;
    for (block, inst) in f.layout_insts() {
        let Some((id, args @ [dst, src, bytes])) = copy_args(f, inst) else {
            continue;
        };
        // A record-length guard can already own this memcpy.
        if int_const(f, bytes).is_some() || copies.iter().any(|site| site.inst == inst) {
            continue;
        }
        // Bound the number of dominator walks even in large decoders.
        let (lo, hi) = if queries < MAX_COPIES {
            queries += 1;
            crate::branch_facts::unsigned_at(f, block, bytes).unwrap_or((0, u64::MAX))
        } else {
            (0, u64::MAX)
        };
        if let Some(ty) = [VECTOR, Type::I64, Type::I32, Type::I16]
            .into_iter()
            .find(|ty| {
                let width = u64::from(ty.bytes().unwrap());
                width <= lo && hi <= 2 * width
            })
        {
            copies.push(CopySite {
                inst,
                args,
                path: CopyPath::ProvenPair(ty),
            });
            continue;
        }
        // Never add a speculative guard to a prior pass's fallback.
        if hi > 8 && f.inst_index(inst) == 0 {
            continue;
        }
        let (path, count) = if hi <= 8
            || (lo <= 8
                && id == Intrinsic::Memmove
                && (short_shift(f, dst, src) || short_shift(f, src, dst)))
        {
            let Some(path) = short_path(f, bytes, hi) else {
                continue;
            };
            (path, &mut short)
        } else if lo <= 32 && (stack_buffer(f, src) || stack_buffer(f, dst)) {
            (
                CopyPath::Buffer {
                    pairs: &[VECTOR, Type::I64],
                    exact: None,
                    bounded: false,
                },
                &mut buffers,
            )
        } else {
            continue;
        };
        if *count < MAX_SITES_PER_BUFFER_KIND {
            copies.push(CopySite { inst, args, path });
            *count += 1;
        }
    }
}

fn record_copies(f: &Function, context: &OptimizationContext, copies: &mut Vec<CopySite>) {
    let calls = || {
        f.layout_insts().filter_map(|(_, inst)| {
            let (id, args) = copy_args(f, inst)?;
            (id == Intrinsic::Memcpy && f.inst_index(inst) != 0).then_some((inst, args))
        })
    };
    copies.extend(
        calls()
            .filter_map(|(inst, args)| {
                let path = record_path(f, args[2])?;
                Some(CopySite { inst, args, path })
            })
            .take(MAX_COPIES + 1),
    );
    if copies.len() > MAX_COPIES
        || !copies.iter().any(|site| site.path == CopyPath::Empty)
        || !copies.iter().any(|site| site.path == CopyPath::Record)
    {
        copies.clear();
    }
    if context.target == VectorTarget::Aarch64Neon && f.is_program_private() {
        let mut buffers = calls().filter_map(|(inst, args)| {
            let [dst, src, bytes] = args;
            let path = short_buffer(f, dst, src, bytes)?;
            Some(CopySite { inst, args, path })
        });
        if let Some(site) = buffers.next()
            && buffers.next().is_none()
        {
            copies.push(site);
        }
    }
    if !copies.is_empty()
        && f.layout_insts().any(|(_, inst)| {
            matches!(
                f.inst_data(inst),
                InstData::InlineAsm { .. }
                    | InstData::X86RflagsRegion { .. }
                    | InstData::Intrinsic {
                        id: Intrinsic::X86RflagsRead | Intrinsic::X86RflagsSwap,
                        ..
                    }
            )
        })
    {
        copies.clear();
    }
}

fn copy_args(f: &Function, inst: Inst) -> Option<(Intrinsic, [Value; 3])> {
    let InstData::Intrinsic { id, args } = f.inst_data(inst) else {
        return None;
    };
    if !matches!(id, Intrinsic::Memcpy | Intrinsic::Memmove)
        || f.inst_loc(inst).is_some()
        || !f.inst_results(inst).is_empty()
    {
        return None;
    }
    Some((*id, args.as_slice().try_into().ok()?))
}

fn record_path(f: &Function, bytes: Value) -> Option<CopyPath> {
    let InstData::Binary {
        op: BinaryOp::Shl,
        args: [count, shift],
    } = *f.inst_data(def(f, bytes)?)
    else {
        return None;
    };
    let InstData::Convert {
        op,
        ty: Type::I64,
        arg,
    } = *f.inst_data(def(f, count)?)
    else {
        return None;
    };
    match (op, f.value_type(arg), int_const(f, shift)) {
        (ConvertOp::Uext, Type::I8, Some(3)) => Some(CopyPath::Empty),
        (ConvertOp::Sext, Type::I32, Some(4)) => Some(CopyPath::Record),
        _ => None,
    }
}

fn loaded_field(f: &Function, value: Value, ty: Type) -> Option<(Value, i64)> {
    let InstData::Load {
        ty: loaded,
        addr,
        flags,
    } = *f.inst_data(def(f, value)?)
    else {
        return None;
    };
    if loaded != ty || flags.volatile {
        return None;
    }
    let (_, [base, offset]) = binary_args(f, addr, BinaryOp::Ptradd)?;
    Some((base, int_const(f, offset)?))
}

// Match a copy between buffer fields of two records, with a signed length
// field immediately after the source buffer pointer.
fn short_buffer(f: &Function, dst: Value, src: Value, bytes: Value) -> Option<CopyPath> {
    let InstData::Convert {
        op: ConvertOp::Sext,
        ty: Type::I64,
        arg,
    } = *f.inst_data(def(f, bytes)?)
    else {
        return None;
    };
    let (src_base, src_offset) = loaded_field(f, src, Type::Ptr)?;
    let (dst_base, dst_offset) = loaded_field(f, dst, Type::Ptr)?;
    let (len_base, len_offset) = loaded_field(f, arg, Type::I32)?;
    (src_base == len_base
        && src_base != dst_base
        && src_offset == dst_offset
        && src_offset.checked_add(8) == Some(len_offset))
    .then_some(CopyPath::Buffer {
        pairs: &[Type::I32],
        exact: None,
        bounded: false,
    })
}

fn specialize(f: &mut Function, site: CopySite) {
    let CopySite {
        inst,
        args: [dst, src, bytes],
        path,
    } = site;
    let flags = MemoryFlags {
        trap_ub: !f.attrs.preserve_memory_faults,
        ..MemoryFlags::default()
    };
    let (pairs, exact, bounded) = match path {
        CopyPath::ProvenPair(ty) => {
            let emit = InsertPoint::Before(inst);
            let width = f
                .ins(emit)
                .iconst(Type::I64, i64::from(ty.bytes().unwrap()));
            let offset = f.ins(emit).isub(bytes, width);
            copy_pair(f, emit, dst, src, ty, offset, flags);
            f.remove_inst(inst);
            return;
        }
        CopyPath::Empty => (&[][..], None, false),
        CopyPath::Record => (&[][..], Some(VECTOR), false),
        CopyPath::Buffer {
            pairs,
            exact,
            bounded,
        } => (pairs, exact, bounded),
    };
    let block = f.inst_block(inst);
    let position = f.inst_index(inst);
    let slow = (!bounded).then(|| f.create_block());
    let tail = f.create_block();
    f.move_insts_to_end(block, position, tail);
    if let Some(slow) = slow {
        f.move_inst(inst, InsertPoint::End(slow));
        f.ins(InsertPoint::End(slow)).jump(tail, &[]);
    } else {
        // All possible positive sizes are handled below. Zero does no work.
        f.remove_inst(inst);
    }
    let slow = slow.unwrap_or(tail);
    let mut gate = InsertPoint::End(block);
    if path == CopyPath::Empty {
        f.ins(gate).brif(bytes, slow, &[], tail, &[]);
        return;
    }
    for (index, &ty) in pairs.iter().enumerate() {
        let fallback = if index + 1 == pairs.len() && exact.is_none() {
            slow
        } else {
            f.create_block()
        };
        let fast = f.create_block();
        let offset = small_memory::guard_two_chunks(f, gate, bytes, ty, fast, fallback);
        let emit = InsertPoint::End(fast);
        copy_pair(f, emit, dst, src, ty, offset, flags);
        f.ins(emit).jump(tail, &[]);
        gate = InsertPoint::End(fallback);
    }
    if let Some(ty) = exact {
        let fast = f.create_block();
        let width = f
            .ins(gate)
            .iconst(Type::I64, i64::from(ty.bytes().unwrap()));
        let fits = f.ins(gate).icmp(IntCC::Eq, bytes, width);
        f.ins(gate).brif(fits, fast, &[], slow, &[]);
        let emit = InsertPoint::End(fast);
        let value = f.ins(emit).load_with_flags(ty, src, flags);
        f.ins(emit).store_with_flags(value, dst, flags);
        f.ins(emit).jump(tail, &[]);
    }
}

fn copy_pair(
    f: &mut Function,
    emit: InsertPoint,
    dst: Value,
    src: Value,
    ty: Type,
    offset: Value,
    flags: MemoryFlags,
) {
    let tail_src = f.ins(emit).ptradd(src, offset);
    let tail_dst = f.ins(emit).ptradd(dst, offset);
    // Both loads precede either store even when the ranges overlap.
    let head = f.ins(emit).load_with_flags(ty, src, flags);
    let last = f.ins(emit).load_with_flags(ty, tail_src, flags);
    f.ins(emit).store_with_flags(head, dst, flags);
    f.ins(emit).store_with_flags(last, tail_dst, flags);
}
