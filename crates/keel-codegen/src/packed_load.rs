//! Load exactly the observed low 64 bits of a splat used only for widening.
use crate::{cover::Cover, kinds::FunctionFacts, select::Selection};
use keel_ir::fxhash::FxHashMap as HashMap;
use keel_ir::{ConvertOp, EntityRef, Function, Inst, InstData, Type, Value, VectorType};

pub(super) enum Target {
    Aarch64,
    X86 { sse41: bool },
}

/// A nonvolatile eight-byte load duplicated into a vector and reinterpreted.
pub(super) fn splat_load(
    func: &Function,
    [load, splat, cast]: [Inst; 3],
) -> Option<(Value, VectorType)> {
    let InstData::Load {
        ty: Type::I64,
        addr,
        flags,
    } = *func.inst_data(load)
    else {
        return None;
    };
    let InstData::VectorSplat {
        ty: Type::Vector(VectorType::I64x2),
        arg,
    } = *func.inst_data(splat)
    else {
        return None;
    };
    if flags.volatile || func.resolve(arg) != func.first_result(load) {
        return None;
    }
    let InstData::Convert {
        op: ConvertOp::Bitcast,
        ty: Type::Vector(ty),
        arg,
    } = *func.inst_data(cast)
    else {
        return None;
    };
    (func.resolve(arg) == func.first_result(splat)).then_some((addr, ty))
}

pub(super) fn select(
    facts: &FunctionFacts<'_>,
    selection: &mut Selection,
    target: Target,
) -> HashMap<Inst, Value> {
    let func = facts.func;
    // Every chain contains a vector splat; skip the use counts without one.
    if !facts.kinds.vector_splat {
        return HashMap::default();
    }
    let cover = match target {
        Target::Aarch64 => Cover::Aarch64PackedLowLoad,
        Target::X86 { .. } => Cover::X86PackedLowLoad,
    };
    let direct_signed_load = matches!(target, Target::X86 { sse41: true });
    let uses = facts.raw_uses();
    let mut selected = HashMap::default();
    for block in func.blocks() {
        for chain in func.block_insts(block).windows(4) {
            let [load, splat, cast, widen] = [chain[0], chain[1], chain[2], chain[3]];
            if !matches!(func.inst_data(splat), InstData::VectorSplat { .. }) {
                continue;
            }
            if chain.iter().any(|&i| !selection.is_free(i)) {
                continue;
            }
            // Keep explicitly distinct source lines as separate boundaries.
            let mut location = None;
            if chain.iter().any(|&i| {
                if let Some(loc) = func.inst_loc(i) {
                    if let Some((file, line)) = location {
                        return file != loc.file || line != loc.line;
                    }
                    location = Some((loc.file, loc.line));
                }
                false
            }) {
                continue;
            }
            let Some((addr, narrow)) = splat_load(func, [load, splat, cast]) else {
                continue;
            };
            let InstData::Convert {
                op: op @ (ConvertOp::SwidenLow | ConvertOp::UwidenLow),
                ty: wide,
                arg,
            } = *func.inst_data(widen)
            else {
                continue;
            };
            if func.resolve(arg) != func.first_result(cast)
                || [load, splat, cast]
                    .iter()
                    .any(|&i| uses[func.first_result(i).index()] != 1)
            {
                continue;
            }
            let Some(wide) = wide.vector() else {
                continue;
            };
            if !narrow.lane_type().is_int()
                || !wide.lane_type().is_int()
                || narrow.lane_type().bytes().unwrap() * 2 != wide.lane_type().bytes().unwrap()
            {
                continue;
            }
            // Every admitted widening observes exactly the low eight bytes.
            // The upper splat lane is unobservable through its sole use chain.
            // Move only across adjacent pure vector operations and retain the
            // original load's selected address leaves.
            // SSE4.1 can widen signed dwords directly from m64 into XMM.
            let signed_dwords = direct_signed_load
                && narrow == VectorType::I32x4
                && wide == VectorType::I64x2
                && op == ConvertOp::SwidenLow
                && chain.iter().all(|&i| {
                    func.inst_loc(i) == func.inst_loc(load)
                        && func.resolve(func.first_result(i)) == func.first_result(i)
                        && !selection.conditions.contains_key(&i)
                });
            let operands = selection.operands(func, load);
            selection.cover(load);
            let root = if signed_dwords {
                selection.cover(splat);
                selection.cover(cast);
                widen
            } else {
                splat
            };
            selection.claim(cover, root);
            selection.set_operands(root, operands);
            selected.insert(root, func.resolve(addr));
        }
    }
    selected
}
