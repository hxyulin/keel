//! Use the incoming registers for immutable, nonescaping byval copies.
//! The backend-local signature must preserve every argument location.
use crate::aggregate_results::{MAX_PROMOTION_VALUES, Pieces, read_piece};
use crate::regalloc::Loc;
use keel_ir::fxhash::FxHashMap;
use keel_ir::{
    AbiParam, BinaryOp, CallConv, Function, Inst, InstData, Intrinsic, Layout, Purpose, Signature,
    Type, Value,
};
use std::borrow::Cow;

#[derive(Default)]
struct Reads {
    pieces: Option<Pieces>,
    offsets: Vec<Inst>,
    loads: Vec<(Inst, usize, Type)>,
    escaped: bool,
}

pub(crate) struct Placement<L> {
    pub(crate) locs: Vec<L>,
    pub(crate) stack: u32,
    pub(crate) stack_align: u32,
}

pub(crate) trait ArgumentLocation: PartialEq {
    /// The registers of a byval argument of this layout.
    fn pieces(&self, layout: &Layout) -> Option<Pieces>;
    /// The register of one of the argument's [`Pieces`].
    fn piece_register(&self, index: usize) -> Option<Loc>;
    fn scalar_register(&self) -> Option<Loc>;
}

impl<L: ArgumentLocation> Placement<L> {
    fn preserves(&self, replacement: &Self, split: &[Option<Pieces>]) -> bool {
        if self.stack != replacement.stack || self.stack_align != replacement.stack_align {
            return false;
        }

        let mut new_locations = replacement.locs.iter();
        for (pieces, old) in split.iter().zip(&self.locs) {
            if let Some(pieces) = pieces {
                for index in 0..pieces.count {
                    let register = old.piece_register(index);
                    if register.is_none()
                        || new_locations.next().and_then(L::scalar_register) != register
                    {
                        return false;
                    }
                }
            } else if new_locations.next() != Some(old) {
                return false;
            }
        }
        new_locations.next().is_none()
    }
}

pub(crate) fn promote<L: ArgumentLocation>(
    f: &mut Cow<'_, Function>,
    debug: bool,
    placement: impl Fn(&Signature) -> Placement<L>,
) {
    if debug
        || f.sig.cc != CallConv::C
        || f.attrs.optnone
        || f.attrs.naked
        || f.attrs.interrupt
        || f.num_values() > MAX_PROMOTION_VALUES
        || f.sig.variadic
        || f.sig.returns_twice
        || f.sig.x86_vector_abi.is_some()
        || f.personality.is_some()
        || !f.debug_vars.is_empty()
        || !f.restrict_params.is_empty()
        || !f.attrs.contract.parameters.is_empty()
        || !f.attrs.contract.parameter_ranges.is_empty()
        || !f
            .sig
            .params
            .iter()
            .any(|p| matches!(p.purpose, Purpose::ByVal(_)))
    {
        return;
    }
    let Some(entry) = f.entry_block() else {
        return;
    };
    let before = placement(&f.sig);
    let params = f.block_params(entry);
    let mut addresses = FxHashMap::<Value, (usize, usize)>::default();
    let mut reads = Vec::<Reads>::new();
    for (index, (&v, (param, loc))) in params
        .iter()
        .zip(f.sig.params.iter().zip(&before.locs))
        .enumerate()
    {
        reads.push(Reads::default());
        if let Purpose::ByVal(layout) = &param.purpose
            && let Some(pieces) = loc.pieces(layout)
            && f.resolve(v) == v
        {
            reads[index].pieces = Some(pieces);
            addresses.insert(v, (index, 0));
        }
    }
    if addresses.is_empty() {
        return;
    }
    // Map address arithmetic directly based on the incoming copy. Other
    // derivations and every non-read use block scalarization of that copy.
    for (_, inst) in f.layout_insts() {
        let data = f.inst_data(inst);
        if matches!(
            data,
            InstData::InlineAsm { .. }
                | InstData::Intrinsic {
                    id: Intrinsic::FrameAddress,
                    ..
                }
        ) || crate::lowering::returns_twice(f, data)
            || data.branch_dests().iter().any(|d| d.block == entry)
        {
            return;
        }
        if let InstData::Binary {
            op: BinaryOp::Ptradd,
            args: [base, delta],
        } = *data
            && let Some(&(param, 0)) = addresses.get(&f.resolve(base))
            && let Some(offset) = crate::fold::iconst(f, delta)
            && let Some(pieces) = reads[param].pieces
            && (0..(pieces.count * pieces.width()) as i64).contains(&offset)
        {
            let v = f.first_result(inst);
            if f.resolve(v) == v {
                addresses.insert(v, (param, offset as usize));
                reads[param].offsets.push(inst);
            }
        }
    }
    for (_, inst) in f.layout_insts() {
        match f.inst_data(inst) {
            InstData::Binary {
                op: BinaryOp::Ptradd,
                ..
            } if addresses.contains_key(&f.first_result(inst)) => {}
            InstData::Load { ty, addr, flags } if !flags.volatile && flags.align <= 8 => {
                if let Some(&(param, offset)) = addresses.get(&f.resolve(*addr)) {
                    let value = f.first_result(inst);
                    let width = match ty {
                        Type::Ptr => 8,
                        Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::F32 | Type::F64 => {
                            ty.bytes().unwrap() as usize
                        }
                        _ => {
                            reads[param].escaped = true;
                            continue;
                        }
                    };
                    let piece = reads[param].pieces.expect("a mapped address").width();
                    if (offset % piece) + width <= piece
                        && offset.is_multiple_of(flags.align as usize)
                        && f.resolve(value) == value
                    {
                        reads[param].loads.push((inst, offset, *ty));
                    } else {
                        reads[param].escaped = true;
                    }
                }
            }
            data => data.for_each_operand(|value| {
                if let Some(&(param, _)) = addresses.get(&f.resolve(value)) {
                    reads[param].escaped = true;
                }
            }),
        }
    }
    let split: Vec<_> = reads
        .iter()
        .map(|r| {
            if r.escaped || r.loads.is_empty() {
                None
            } else {
                r.pieces
            }
        })
        .collect();
    if split.iter().all(Option::is_none) {
        return;
    }
    let mut sig = f.sig.clone();
    sig.params.clear();
    for (pieces, p) in split.iter().zip(&f.sig.params) {
        if let Some(Pieces { ty, count }) = *pieces {
            sig.params
                .extend(std::iter::repeat_n(AbiParam::new(ty), count));
        } else {
            sig.params.push(p.clone());
        }
    }
    if !before.preserves(&placement(&sig), &split) {
        return;
    }

    let params = params.to_vec();
    let out = f.to_mut();
    // Record only this ABI rewrite. Following pre-existing aliases could
    // expose a later assignment at function entry.
    let debug_params = out.debug_values.iter().any(|v| v.param.is_some());
    let mut replacements = FxHashMap::default();
    for i in (0..params.len()).rev() {
        out.remove_block_param(entry, i);
    }
    out.sig = sig;
    for (&v, (pieces, reads)) in params.iter().zip(split.into_iter().zip(reads)) {
        let Some(pieces) = pieces else {
            let new = out.append_block_param(entry, out.value_type(v));
            if out.resolve(v) == v {
                out.replace_all_uses(v, new);
                if debug_params {
                    replacements.insert(v, new);
                }
            }
            continue;
        };
        let registers: Vec<_> = (0..pieces.count)
            .map(|_| out.append_block_param(entry, pieces.ty))
            .collect();
        for (load, offset, ty) in reads.loads {
            let register = registers[offset / pieces.width()];
            let value = read_piece(out, load, register, offset % pieces.width(), ty);
            if debug_params && out.inst_block(load) == entry && out.inst_loc(load).is_none() {
                replacements.insert(out.first_result(load), value);
            }
            out.replace_all_uses(out.first_result(load), value);
            out.remove_inst(load);
        }
        for inst in reads.offsets {
            out.remove_inst(inst);
        }
    }
    for var in &mut out.debug_values {
        if var.param.is_some()
            && let Some(binding) = var.value
        {
            var.value = binding.remap(|v| Some(*replacements.get(&v).unwrap_or(&v)));
        }
    }
}
