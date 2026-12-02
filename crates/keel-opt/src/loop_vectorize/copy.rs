//! Widen eight-byte forward copy and fill loops with guarded ranges.
use super::*;
use crate::loop_ir::{has_debug, ptr_bits, redirect};
use keel_ir::{MemoryFlags, StackSlot};

pub(crate) static LOOP_COPY: crate::BuiltinPass = crate::BuiltinPass::serial(
    "loop-copy",
    "widen guarded forward word copies and fills while preserving overlap",
    |f, _| {
        if has_debug(f) {
            return false;
        }
        let blocks = f.blocks().collect::<Vec<_>>();
        let mut changed = false;
        for block in blocks {
            if let Some(candidate) = analyze(f, block) {
                widen(f, candidate);
                changed = true;
            }
        }
        changed
    },
    crate::PassFamily::Vectorize,
);

enum Source {
    Copy,
    Fill(StackSlot),
}

struct WordLoop {
    scalar: Block,
    incoming: Inst,
    end: Value,
    source: Source,
    load: MemoryFlags,
    store: MemoryFlags,
}

fn forward_bound(f: &Function, block: Block, cond: Value, next: Value) -> Option<(Inst, Value)> {
    let compare = def(f, cond)?;
    let D::Icmp { cond, args } = *f.inst_data(compare) else {
        return None;
    };
    let [lhs, rhs] = args.map(|v| f.resolve(v));
    let next = f.resolve(next);
    let end = match cond {
        IntCC::Ult if lhs == next => rhs,
        IntCC::Ugt if rhs == next => lhs,
        _ => return None,
    };
    (def(f, end).is_none_or(|i| f.inst_block(i) != block)).then_some((compare, end))
}

fn analyze(f: &Function, block: Block) -> Option<WordLoop> {
    let params = f.block_params(block);
    let (dst, src) = match *params {
        [dst, src] => (dst, Some(src)),
        [dst] => (dst, None),
        _ => return None,
    };
    if params.iter().any(|&p| f.value_type(p) != Type::Ptr) {
        return None;
    }
    let body = f.block_insts(block);
    let &term = body.last()?;
    let D::Brif { cond, dests } = f.inst_data(term) else {
        return None;
    };
    let back = &dests[0];
    if back.block != block || dests[1].block == block || back.args.len() != params.len() {
        return None;
    }
    let advance_dst = word_advance(f, back.args[0], dst)?;
    let advance_src = match src {
        Some(src) => Some(word_advance(f, back.args[1], src)?),
        None => None,
    };
    let (compare, end) = forward_bound(f, block, *cond, back.args[0])?;
    if end == dst || Some(end) == src {
        return None;
    }

    let mut read = None;
    let mut write = None;
    for &inst in body {
        if f.inst_loc(inst).is_some() {
            return None;
        }
        if [term, compare, advance_dst].contains(&inst) || advance_src == Some(inst) {
            continue;
        }
        match *f.inst_data(inst) {
            D::Iconst { .. } => {}
            D::StackAddr { .. } if src.is_none() => {}
            D::Load {
                ty: Type::I64,
                addr,
                flags,
            } if !flags.volatile && read.is_none() => {
                let source = if let Some(src) = src {
                    if f.resolve(addr) != src || !(flags.notrap || flags.trap_ub) {
                        return None;
                    }
                    Source::Copy
                } else {
                    let D::StackAddr { slot } = *f.inst_data(def(f, addr)?) else {
                        return None;
                    };
                    if !flags.notrap || f.stack_slot(slot).size < 8 {
                        return None;
                    }
                    Source::Fill(slot)
                };
                read = Some((source, f.first_result(inst), flags));
            }
            D::Store { addr, value, flags }
                if f.resolve(addr) == dst
                    && !flags.volatile
                    && (flags.notrap || flags.trap_ub)
                    && write.is_none() =>
            {
                // Forward copies require the load to precede the store.
                if src.is_some() && read.is_none() {
                    return None;
                }
                write = Some((f.resolve(value), flags));
            }
            _ => return None,
        }
    }
    let (source, loaded, load) = read?;
    let (stored, store) = write?;
    if loaded != stored {
        return None;
    }
    if Some(block) == f.entry_block() {
        return None;
    }
    Some(WordLoop {
        scalar: block,
        incoming: forward_entry(f, &crate::analysis::get(f), block, block)?,
        end,
        source,
        load,
        store,
    })
}

fn widen(f: &mut Function, c: WordLoop) {
    let guard = f.create_block();
    let fill = matches!(c.source, Source::Fill(_));
    let prepare = fill.then(|| f.create_block());
    let vector = f.create_block();
    let dst = f.append_block_param(guard, Type::Ptr);
    let src = (!fill).then(|| f.append_block_param(guard, Type::Ptr));
    let d = f.append_block_param(vector, Type::Ptr);
    let s = (!fill).then(|| f.append_block_param(vector, Type::Ptr));
    let source = match c.source {
        Source::Copy => src.unwrap(),
        Source::Fill(slot) => emit(f, guard, D::StackAddr { slot }),
    };

    let dst_bits = ptr_bits(f, guard, dst);
    let src_bits = ptr_bits(f, guard, source);
    let end = ptr_bits(f, guard, c.end);
    let chunk = iconst(f, guard, Type::I64, 32);
    let limit = bin(f, guard, B::Isub, end, chunk);
    let pattern = if let Some(prepare) = prepare {
        let valid_limit = cmp(f, guard, IntCC::Uge, end, chunk);
        let fits = cmp(f, guard, IntCC::Ult, dst_bits, limit);
        let valid_trip = bin(f, guard, B::And, valid_limit, fits);
        // The entire range must leave the hoisted pattern word untouched.
        let word = iconst(f, guard, Type::I64, 8);
        let distance = bin(f, guard, B::Isub, dst_bits, src_bits);
        let before = cmp(f, guard, IntCC::Ule, src_bits, dst_bits);
        let separated = cmp(f, guard, IntCC::Uge, distance, word);
        let earlier = bin(f, guard, B::And, before, separated);
        let after = cmp(f, guard, IntCC::Uge, src_bits, end);
        let disjoint = bin(f, guard, B::Or, earlier, after);
        let safe = bin(f, guard, B::And, valid_trip, disjoint);
        branch(f, guard, safe, prepare, vec![], c.scalar, vec![dst]);
        let pattern = emit(
            f,
            prepare,
            D::Load {
                ty: Type::I64,
                addr: source,
                flags: c.load,
            },
        );
        let splat = emit(
            f,
            prepare,
            D::VectorSplat {
                ty: Type::Vector(VectorType::I64x2),
                arg: pattern,
            },
        );
        jump(f, prepare, vector, vec![dst]);
        Some(splat)
    } else {
        // Both loads can precede the stores if the destination trails the
        // source by at least one whole chunk.
        let distance = bin(f, guard, B::Isub, dst_bits, src_bits);
        let forward = cmp(f, guard, IntCC::Uge, dst_bits, src_bits);
        let separated = cmp(f, guard, IntCC::Uge, distance, chunk);
        let valid_limit = cmp(f, guard, IntCC::Uge, end, chunk);
        let fits = cmp(f, guard, IntCC::Ult, dst_bits, limit);
        let aliases_safe = bin(f, guard, B::And, forward, separated);
        let trip = bin(f, guard, B::And, valid_limit, fits);
        let safe = bin(f, guard, B::And, aliases_safe, trip);
        let args = vec![dst, source];
        branch(f, guard, safe, vector, args.clone(), c.scalar, args);
        None
    };

    let half = iconst(f, vector, Type::I64, 16);
    let high_dst = bin(f, vector, B::Ptradd, d, half);
    let values = if let Some(pattern) = pattern {
        [pattern; 2]
    } else {
        let s = s.unwrap();
        let high_src = bin(f, vector, B::Ptradd, s, half);
        let ty = Type::Vector(VectorType::I8x16);
        let mut high_load = c.load;
        high_load.align = high_load.align.min(16);
        [(s, c.load), (high_src, high_load)]
            .map(|(addr, flags)| emit(f, vector, D::Load { ty, addr, flags }))
    };
    let mut high_store = c.store;
    high_store.align = high_store.align.min(16);
    for ((addr, value), flags) in [d, high_dst]
        .into_iter()
        .zip(values)
        .zip([c.store, high_store])
    {
        f.append_inst(vector, D::Store { value, addr, flags });
    }
    let next_dst = bin(f, vector, B::Ptradd, d, chunk);
    let mut next = vec![next_dst];
    if let Some(s) = s {
        next.push(bin(f, vector, B::Ptradd, s, chunk));
    }
    let next_bits = ptr_bits(f, vector, next_dst);
    let more = cmp(f, vector, IntCC::Ult, next_bits, limit);
    // The final scalar iteration produces the original exit values.
    branch(f, vector, more, vector, next.clone(), c.scalar, next);
    redirect(f, c.incoming, c.scalar, guard);
}
