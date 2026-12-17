//! Copies of a branch edge that may run before the branch.
//!
//! An edge with copies needs code of its own, and a jump unless its block comes
//! next: `b.hs exit; mov x0, x1; b header`. When nothing on the other edge needs
//! the registers the copies write, they can run on both edges, and the branch
//! then goes to the block itself: `mov x0, x1; b.lo header`. Copies leave NZCV
//! alone, so they can follow the compare.
//!
//! This decides which edges allow it. The emitter decides where it pays, once
//! it knows which blocks are neighbours.

use crate::regalloc::occupancy::Occupancy;
use crate::regalloc::{Allocation, AllocationInput, Loc, ValuePart};
use keel_ir::dominators::ControlFlowGraph;
use keel_ir::fxhash::FxHashSet as HashSet;
use keel_ir::{BlockCall, EntityRef, Function, Inst, InstData};

/// Copies that the other edge may execute for nothing.
const LIMIT: usize = 4;

/// Branches with the successor whose copies may run early. The frame renames
/// registers after this, which keeps what is free, so no register is named here.
pub(super) type Edges = HashSet<(Inst, usize)>;

/// Finds the edges whose copies may run early. `reserved` has the registers that
/// hold a value throughout each block beyond its live range, by block.
pub(super) fn plan(input: &AllocationInput<'_>, alloc: &Allocation, reserved: &[u32]) -> Edges {
    let func = input.func;
    let mut edges = Edges::default();
    let mut occupancy = None;
    for &block in &alloc.order {
        let Some(&branch) = func.block_insts(block).last() else {
            continue;
        };
        let InstData::Brif { ref dests, .. } = *func.inst_data(branch) else {
            continue;
        };
        if dests[0].block == dests[1].block
            || (0..2).any(|edge| !alloc.edits.edge(branch, edge).is_empty())
        {
            continue;
        }
        for edge in 0..2 {
            let (dest, other) = (&dests[edge], &dests[1 - edge]);
            let Some(written) = written_registers(func, alloc, branch, dest) else {
                continue;
            };
            let mut held = u64::from(reserved.get(other.block.index()).copied().unwrap_or(0));
            held |= (alloc.edits.block_gpr_reservations.get(&other.block)).map_or(0, |&mask| mask);
            if written & held != 0 || written & read_registers(func, alloc, branch, other) != 0 {
                continue;
            }
            let occupancy = occupancy.get_or_insert_with(|| {
                Occupancy::new(input, &ControlFlowGraph::compute(func), alloc)
            });
            // The edge writes the parameters of its block after the branch.
            let params = func.block_params(other.block);
            let entry = occupancy.entry(other.block);
            if (0..32)
                .filter(|&register| written & 1 << register != 0)
                .all(|register| occupancy.is_free(register, &[entry], |v| params.contains(&v)))
            {
                edges.insert((branch, edge));
            }
        }
    }
    edges
}

/// The registers that the copies of an edge write, if they are few and write
/// general registers alone.
pub(super) fn written_registers(
    func: &Function,
    alloc: &Allocation,
    branch: Inst,
    dest: &BlockCall,
) -> Option<u64> {
    let index = alloc.edits.instruction_index(branch);
    let mut written = 0u64;
    let mut copies = 0;
    for (&param, &arg) in func.block_params(dest.block).iter().zip(&dest.args) {
        let arg = func.resolve(arg);
        for high in [false, true] {
            let Some(to) = alloc.param_loc(dest.block, ValuePart { value: param, high }) else {
                continue;
            };
            let from = alloc.edge_arg_loc(func, branch, index, ValuePart { value: arg, high })?;
            if to == from {
                continue;
            }
            let Loc::Reg(register @ 0..32) = to else {
                return None;
            };
            if !matches!(from, Loc::Reg(_) | Loc::Remat(_)) {
                return None;
            }
            written |= 1 << register;
            copies += 1;
        }
    }
    (1..=LIMIT).contains(&copies).then_some(written)
}

/// The registers that an edge passes on.
fn read_registers(func: &Function, alloc: &Allocation, branch: Inst, dest: &BlockCall) -> u64 {
    let index = alloc.edits.instruction_index(branch);
    let mut read = 0;
    for &arg in &dest.args {
        let value = func.resolve(arg);
        for high in [false, true] {
            if let Some(Loc::Reg(register)) =
                alloc.edge_arg_loc(func, branch, index, ValuePart { value, high })
            {
                read |= 1u64.checked_shl(register.into()).unwrap_or(0);
            }
        }
    }
    read
}
