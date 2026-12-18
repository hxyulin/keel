//! Builds a constant in each register that a copy would move it to.
//!
//! The allocator gives a constant one register. When every use is a copy (a
//! call argument, a block argument or a return value), the function builds the
//! constant once and moves it once per use, and the constant holds its
//! register in between: a callee-saved one when a call comes between the
//! uses. Such a constant gets [`Loc::Remat`] instead, so that each copy
//! builds it in the copy's destination.
use super::*;
use crate::regalloc::{AllocationInput, ValuePart};

struct Constant {
    value: Value,
    register: u8,
    /// Operands that read the constant.
    uses: u32,
    /// The operands among them that only copy it.
    copies: u32,
    /// Instructions the copies take with the constant in its register.
    moves: u32,
    /// Instructions the copies take when each builds the constant.
    builds: u32,
}

pub(super) fn build_in_place(
    input: &AllocationInput<'_>,
    call_layouts: &HashMap<Inst, abi::CallLayout>,
    linux: bool,
    alloc: &mut Allocation,
) {
    let func = input.func;
    let selection = input.selection;
    let mut constants: Vec<Constant> = Vec::new();
    // One more than the constant's position in `constants`.
    let mut index: Vec<u32> = Vec::new();
    for &block in &alloc.order {
        for &inst in func.block_insts(block) {
            if selection.covered(inst) {
                continue;
            }
            let data = func.inst_data(inst);
            if matches!(
                data,
                InstData::Iconst { .. }
                    | InstData::Convert {
                        op: ConvertOp::IntToPtr,
                        ..
                    }
            ) {
                let value = func.first_result(inst);
                if let Some(Loc::Reg(register)) = alloc.loc(value)
                    && match (data, regalloc::remat_recipe(func, value)) {
                        (InstData::Iconst { ty, imm }, Some(RematRecipe::Iconst(_))) => {
                            single_instruction(*ty, *imm)
                        }
                        (_, Some(RematRecipe::NullPtr)) => true,
                        _ => false,
                    }
                {
                    if index.is_empty() {
                        index.resize(func.num_values(), 0);
                    }
                    constants.push(Constant {
                        value,
                        register,
                        uses: 0,
                        copies: 0,
                        moves: 0,
                        builds: 0,
                    });
                    index[value.index()] = constants.len() as u32;
                }
                // An inttoptr still reads its integer operand.
                if matches!(data, InstData::Iconst { .. }) {
                    continue;
                }
            }
            if constants.is_empty() {
                continue;
            }
            let mut read = false;
            selection.for_each_operand(func, inst, |value| {
                if let Some(k) = index[value.index()].checked_sub(1) {
                    constants[k as usize].uses += 1;
                    read = true;
                }
            });
            if !read {
                continue;
            }
            copies(
                func,
                alloc,
                call_layouts,
                linux,
                inst,
                |value, destination| {
                    let Some(k) = index[value.index()].checked_sub(1) else {
                        return;
                    };
                    let constant = &mut constants[k as usize];
                    constant.copies += 1;
                    match destination {
                        None => {}
                        Some(Loc::Reg(r)) => {
                            constant.moves += u32::from(r != constant.register);
                            constant.builds += 1;
                        }
                        // A scratch register takes the constant on its way.
                        Some(_) => {
                            constant.moves += 1;
                            constant.builds += 2;
                        }
                    }
                },
            );
        }
    }
    if constants.is_empty() {
        return;
    }
    // A constant with another location at some instruction stays where it
    // is, and so does one in a register that a call site saves and restores.
    alloc.edits.for_each_binding(|part, _| {
        if let Some(k) = index[part.value.index()].checked_sub(1) {
            constants[k as usize].uses = u32::MAX;
        }
    });
    let mut saved = 0u64;
    alloc.edits.for_each_transfer(|(dst, src)| {
        if let (Loc::Stack(_), Loc::Reg(r)) = (dst, src) {
            saved |= 1u64.checked_shl(r.into()).unwrap_or(0);
        }
    });
    let mut freed = 0u64;
    for constant in &constants {
        let bit = 1u64.checked_shl(constant.register.into()).unwrap_or(0);
        // The definition is the instruction this removes.
        if constant.uses != constant.copies
            || constant.builds == 0
            || constant.builds > constant.moves
            || saved & bit != 0
        {
            continue;
        }
        alloc.locs[0][constant.value.index()] = Some(Loc::Remat(constant.value));
        freed |= bit;
    }
    if freed != 0 {
        let mentioned = alloc.mentioned_gprs();
        alloc.callee_saved_used.retain(|&r| {
            let bit = 1u64.checked_shl(r.into()).unwrap_or(0);
            freed & bit == 0 || mentioned & bit != 0
        });
    }
}

/// Whether one `movz` or `movn` builds the constant.
fn single_instruction(ty: Type, imm: i64) -> bool {
    let bits = extended_constant(ty, imm, false) as u64;
    constant_plan::Plan::new(bits, !fits_w(ty))
        .patches()
        .next()
        .is_none()
}

/// Calls `visit` with each operand that `inst` only copies, and the
/// destination of the copy: `None` when the copy needs no instruction.
fn copies(
    func: &Function,
    alloc: &Allocation,
    call_layouts: &HashMap<Inst, abi::CallLayout>,
    linux: bool,
    inst: Inst,
    mut visit: impl FnMut(Value, Option<Loc>),
) {
    match func.inst_data(inst) {
        InstData::Return { args } => {
            if let [value] = **args {
                let value = func.resolve(value);
                visit(value, Some(return_loc(func.value_type(value))));
            } else if let Ok(registers) = abi::multi_result_locs(&func.sig) {
                for (&value, register) in args.iter().zip(registers) {
                    visit(func.resolve(value), Some(register));
                }
            }
        }
        InstData::Jump { dest } => block_copies(func, alloc, dest, &mut visit),
        InstData::Brif { dests, .. } => {
            for dest in dests {
                block_copies(func, alloc, dest, &mut visit);
            }
        }
        InstData::Call { args, .. } | InstData::CallIndirect { args, .. } => {
            let Some(signature) = func.call_signature(inst) else {
                return;
            };
            let computed;
            let layout = match call_layouts.get(&inst) {
                Some(layout) => layout,
                None => {
                    let kinds = arg_kinds(func, &signature.params, args);
                    computed = abi::CallLayout::new(&kinds, signature.params.len(), linux);
                    &computed
                }
            };
            for (&arg, location) in args.iter().zip(&layout.locations) {
                if let ArgLoc::Value(Slot::Reg(register)) = *location {
                    visit(func.resolve(arg), Some(register));
                }
            }
        }
        _ => {}
    }
}

fn block_copies(
    func: &Function,
    alloc: &Allocation,
    dest: &keel_ir::BlockCall,
    visit: &mut impl FnMut(Value, Option<Loc>),
) {
    for (&param, &arg) in func.block_params(dest.block).iter().zip(&dest.args) {
        visit(
            func.resolve(arg),
            alloc.param_loc(dest.block, ValuePart::low(param)),
        );
    }
}
