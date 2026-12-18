//! Specialize short dynamic copies of records and byte buffers.
use crate::ir_match::{def, int_const};
use crate::{OptimizationContext, VectorTarget, small_memory};
use keel_ir::{
    BinaryOp, Block, ConvertOp, Function, InsertPoint, Inst, InstData, IntCC, Intrinsic,
    MemoryFlags, Type, Value, VectorType,
};

const MAX_COPIES: usize = 8;
const MAX_SITES_PER_BUFFER_KIND: usize = 2;

#[derive(Clone, Copy, PartialEq, Eq)]
enum CopyPath {
    Empty,
    Record,
    ShortBuffer,
    ByteShift,
    StackBuffer,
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

fn buffer_copies(f: &Function, copies: &mut Vec<CopySite>) {
    let mut shifts = 0;
    let mut buffers = 0;
    for (_, inst) in f.layout_insts() {
        let Some((id, args @ [dst, src, bytes])) = copy_args(f, inst) else {
            continue;
        };
        let Some(source) = def(f, src) else { continue };
        let (path, count) = match (id, f.inst_data(source)) {
            // Shift a byte buffer left by one.
            (
                Intrinsic::Memmove,
                InstData::Binary {
                    op: BinaryOp::Ptradd,
                    args: [base, offset],
                },
            ) if f.resolve(*base) == f.resolve(dst) && int_const(f, *offset) == Some(1) => {
                (CopyPath::ByteShift, &mut shifts)
            }
            // Flush a small stack buffer, e.g. the digits of a number.
            (Intrinsic::Memcpy, InstData::StackAddr { slot })
                if (16..=32).contains(&f.stack_slot(*slot).size) =>
            {
                (CopyPath::StackBuffer, &mut buffers)
            }
            _ => continue,
        };
        // A record-length guard can already own this memcpy.
        if *count < MAX_SITES_PER_BUFFER_KIND
            && int_const(f, bytes).is_none()
            && !copies.iter().any(|site| site.inst == inst)
        {
            copies.push(CopySite { inst, args, path });
            *count += 1;
        }
    }
}

fn record_copies(f: &Function, context: &OptimizationContext, copies: &mut Vec<CopySite>) {
    let calls = || {
        f.layout_insts().filter_map(|(_, inst)| {
            let (id, args) = copy_args(f, inst)?;
            (id == Intrinsic::Memcpy).then_some((inst, args))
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
    if context.target == VectorTarget::Aarch64Neon && f.local {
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
    // Skip the isolated fallback emitted by an earlier invocation.
    if f.inst_index(inst) == 0 {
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
    let InstData::Binary {
        op: BinaryOp::Ptradd,
        args: [base, offset],
    } = *f.inst_data(def(f, addr)?)
    else {
        return None;
    };
    Some((f.resolve(base), int_const(f, offset)?))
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
    .then_some(CopyPath::ShortBuffer)
}

fn specialize(f: &mut Function, site: CopySite) {
    let CopySite {
        inst,
        args: [_, _, bytes],
        path,
    } = site;
    let block = f.inst_block(inst);
    let position = f.inst_index(inst);
    let slow = f.create_block();
    let tail = f.create_block();
    f.move_insts_to_end(block, position, tail);
    f.move_inst(inst, InsertPoint::End(slow));
    f.ins(InsertPoint::End(slow)).jump(tail, &[]);

    let gate = InsertPoint::End(block);
    match path {
        CopyPath::Empty => {
            f.ins(gate).brif(bytes, slow, &[], tail, &[]);
        }
        CopyPath::Record => copy_exact(
            f,
            gate,
            site.args,
            Type::Vector(VectorType::I8x16),
            slow,
            tail,
        ),
        CopyPath::ShortBuffer => copy_chunks(f, gate, site.args, Type::I32, slow, tail),
        CopyPath::ByteShift => {
            let small = f.create_block();
            let single = f.create_block();
            copy_chunks(f, gate, site.args, Type::I32, small, tail);
            copy_chunks(
                f,
                InsertPoint::End(small),
                site.args,
                Type::I16,
                single,
                tail,
            );
            copy_exact(f, InsertPoint::End(single), site.args, Type::I8, slow, tail);
        }
        CopyPath::StackBuffer => {
            let medium = f.create_block();
            copy_chunks(
                f,
                gate,
                site.args,
                Type::Vector(VectorType::I8x16),
                medium,
                tail,
            );
            copy_chunks(
                f,
                InsertPoint::End(medium),
                site.args,
                Type::I64,
                slow,
                tail,
            );
        }
    }
}

fn copy_exact(
    f: &mut Function,
    gate: InsertPoint,
    [dst, src, bytes]: [Value; 3],
    ty: Type,
    fallback: Block,
    tail: Block,
) {
    let fast = f.create_block();
    let width = f
        .ins(gate)
        .iconst(Type::I64, i64::from(ty.bytes().unwrap()));
    let fits = f.ins(gate).icmp(IntCC::Eq, bytes, width);
    f.ins(gate).brif(fits, fast, &[], fallback, &[]);
    let flags = MemoryFlags {
        trap_ub: !f.attrs.preserve_memory_faults,
        ..MemoryFlags::default()
    };
    let emit = InsertPoint::End(fast);
    let value = f.ins(emit).load_with_flags(ty, src, flags);
    f.ins(emit).store_with_flags(value, dst, flags);
    f.ins(emit).jump(tail, &[]);
}

fn copy_chunks(
    f: &mut Function,
    gate: InsertPoint,
    [dst, src, bytes]: [Value; 3],
    ty: Type,
    fallback: Block,
    tail: Block,
) {
    let fast = f.create_block();
    let offset = small_memory::guard_two_chunks(f, gate, bytes, ty, fast, fallback);
    let emit = InsertPoint::End(fast);
    let tail_src = f.ins(emit).ptradd(src, offset);
    let tail_dst = f.ins(emit).ptradd(dst, offset);
    let flags = MemoryFlags {
        trap_ub: !f.attrs.preserve_memory_faults,
        ..MemoryFlags::default()
    };
    // Load both chunks before either store, since the source and
    // destination may overlap. Overlapping stores agree byte for byte.
    let head = f.ins(emit).load_with_flags(ty, src, flags);
    let last = f.ins(emit).load_with_flags(ty, tail_src, flags);
    f.ins(emit).store_with_flags(head, dst, flags);
    f.ins(emit).store_with_flags(last, tail_dst, flags);
    f.ins(emit).jump(tail, &[]);
}
