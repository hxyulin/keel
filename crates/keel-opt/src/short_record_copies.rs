//! Specialize short dynamic record copies and overlapping byte shifts.
use crate::ir_match::{def, int_const};
use crate::{OptimizationContext, VectorTarget, small_memory};
use keel_ir::{
    BinaryOp, ConvertOp, Function, InsertPoint, Inst, InstData, IntCC, Intrinsic, MemoryFlags,
    Type, Value, VectorType,
};

const MAX_COPIES: usize = 8;
const MAX_BYTE_SHIFTS: usize = 2;

#[derive(Clone, Copy, PartialEq, Eq)]
enum CopyPath {
    Empty,
    Record,
    ShortBuffer,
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
        // Shifting a byte buffer left by one often moves just a few bytes.
        // Keep the original operation for all lengths outside 4..=8.
        copies.extend(
            f.layout_insts()
                .filter_map(|(_, inst)| {
                    let args = copy_args(f, inst, Intrinsic::Memmove)?;
                    let [dst, src, bytes] = args;
                    if int_const(f, bytes).is_some() {
                        return None;
                    }
                    let InstData::Binary {
                        op: BinaryOp::Ptradd,
                        args: [base, offset],
                    } = *f.inst_data(def(f, src)?)
                    else {
                        return None;
                    };
                    (f.resolve(base) == f.resolve(dst) && int_const(f, offset) == Some(1))
                        .then_some(CopySite {
                            inst,
                            args,
                            path: CopyPath::ShortBuffer,
                        })
                })
                .take(MAX_BYTE_SHIFTS),
        );
    }
    if copies.is_empty() {
        return false;
    }
    for site in copies {
        specialize(f, site);
    }
    true
}

fn record_copies(f: &Function, context: &OptimizationContext, copies: &mut Vec<CopySite>) {
    let calls = || {
        f.layout_insts()
            .filter_map(|(_, inst)| Some((inst, copy_args(f, inst, Intrinsic::Memcpy)?)))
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

fn copy_args(f: &Function, inst: Inst, kind: Intrinsic) -> Option<[Value; 3]> {
    let InstData::Intrinsic { id, args } = f.inst_data(inst) else {
        return None;
    };
    if *id != kind || f.inst_loc(inst).is_some() || !f.inst_results(inst).is_empty() {
        return None;
    }
    // Skip the isolated fallback emitted by an earlier invocation.
    if f.inst_index(inst) == 0 {
        return None;
    }
    args.as_slice().try_into().ok()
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
        args: [dst, src, bytes],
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
        CopyPath::Record => {
            let fast = f.create_block();
            let sixteen = f.ins(gate).iconst(Type::I64, 16);
            let one = f.ins(gate).icmp(IntCC::Eq, bytes, sixteen);
            f.ins(gate).brif(one, fast, &[], slow, &[]);
            let flags = MemoryFlags {
                trap_ub: !f.attrs.preserve_memory_faults,
                ..MemoryFlags::default()
            };
            let emit = InsertPoint::End(fast);
            let value = f
                .ins(emit)
                .load_with_flags(Type::Vector(VectorType::I8x16), src, flags);
            f.ins(emit).store_with_flags(value, dst, flags);
            f.ins(emit).jump(tail, &[]);
        }
        CopyPath::ShortBuffer => {
            let fast = f.create_block();
            let offset = small_memory::guard_two_words(f, gate, bytes, fast, slow);
            let emit = InsertPoint::End(fast);
            let tail_src = f.ins(emit).ptradd(src, offset);
            let tail_dst = f.ins(emit).ptradd(dst, offset);
            let flags = MemoryFlags {
                trap_ub: !f.attrs.preserve_memory_faults,
                ..MemoryFlags::default()
            };
            // Load both words before either store, since the source and
            // destination may overlap. Overlapping stores agree byte for byte.
            let head = f.ins(emit).load_with_flags(Type::I32, src, flags);
            let last = f.ins(emit).load_with_flags(Type::I32, tail_src, flags);
            f.ins(emit).store_with_flags(head, dst, flags);
            f.ins(emit).store_with_flags(last, tail_dst, flags);
            f.ins(emit).jump(tail, &[]);
        }
    }
}
