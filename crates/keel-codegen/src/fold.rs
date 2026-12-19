//! Folding values into the instructions that use them, shared by the
//! targets. Each target says which operands of an instruction it can
//! encode in the instruction itself (a stack address as a memory operand,
//! a constant as an immediate); a value folded into every one of its uses
//! needs no code of its own.

#[cfg(test)]
use keel_ir::fxhash::FxHashSet as HashSet;
use keel_ir::{
    BinaryOp, ConvertOp, EntityRef, Function, Inst, InstData, Type, Value, ValueDef, VectorType,
};

/// The value of `v` if an `iconst` defines it, or zero for a null pointer.
pub(crate) fn iconst(func: &Function, v: Value) -> Option<i64> {
    let ValueDef::Result(inst, _) = func.value_def(func.resolve(v)) else {
        return None;
    };
    match *func.inst_data(inst) {
        InstData::Iconst { ty, imm } if ty != Type::I128 => Some(imm),
        ref data if null_input(func, data).is_some() => Some(0),
        _ => None,
    }
}

/// The zero that `data` converts to a null pointer. The conversion needs no
/// register for it: it is a constant like any other.
pub(crate) fn null_input(func: &Function, data: &InstData) -> Option<Value> {
    let InstData::Convert {
        op: ConvertOp::IntToPtr,
        ty: Type::Ptr,
        arg,
    } = *data
    else {
        return None;
    };
    let arg = func.resolve(arg);
    let ValueDef::Result(inst, 0) = func.value_def(arg) else {
        return None;
    };
    matches!(func.inst_data(inst), InstData::Iconst { imm: 0, .. }).then_some(arg)
}

/// The actual producer's sole result, which cannot have been redirected.
pub(crate) fn fresh_result(func: &Function, inst: Inst, ty: Type) -> Option<Value> {
    let [result] = *func.inst_results(inst) else {
        return None;
    };
    (func.resolve(result) == result
        && func.value_def(result) == ValueDef::Result(inst, 0)
        && func.value_type(result) == ty)
        .then_some(result)
}

/// Find a literal splat, checking both producers and allowing operand aliases.
pub(crate) fn exact_int_splat(func: &Function, value: Value, ty: VectorType) -> Option<i64> {
    let value = func.resolve(value);
    let ValueDef::Result(splat, 0) = func.value_def(value) else {
        return None;
    };
    let InstData::VectorSplat { ty: declared, arg } = *func.inst_data(splat) else {
        return None;
    };
    if declared != Type::Vector(ty) || fresh_result(func, splat, declared) != Some(value) {
        return None;
    }
    let arg = func.resolve(arg);
    let ValueDef::Result(constant, 0) = func.value_def(arg) else {
        return None;
    };
    let InstData::Iconst { ty: lane, imm } = *func.inst_data(constant) else {
        return None;
    };
    (lane == ty.lane_type() && fresh_result(func, constant, lane) == Some(arg)).then_some(imm)
}

/// Whether a materialized narrow value has zero bits from its IR width up to
/// bit 31, and the whole register if it is no argument: see
/// [`same_bits_extended`] for a 64-bit use.
/// This is a definition invariant, not a property of narrow types: block
/// parameters (even with clean incoming edges), calls, truncations and narrow
/// arithmetic do not qualify, and arguments only as [`extended_argument`] says.
/// Resolve aliases before inspecting the definition.
///
/// Plain i8/i16 loads write a zero-extended full GPR on both targets. AArch64
/// comparisons, i32 loads and i32 arithmetic other than division write the
/// whole W register. x86 SETcc only writes a byte.
/// Both emitters' scalar register/stack transfers, including Fast/Full spills,
/// edge copies and experimental allocation edits, copy all 64 bits. Thus the
/// invariant follows the value through allocation, without tracking registers.
/// Covered/selected producers and unassigned/rematerialized definitions are
/// deliberately excluded: their machine definition need not be the plain one.
pub(crate) fn zero_extended_narrow(
    func: &Function,
    selection: &crate::select::Selection,
    alloc: &crate::regalloc::Allocation,
    value: Value,
    target: NarrowTarget,
) -> bool {
    // Producers examined through bitwise operations.
    const DEPTH: u32 = 3;
    zero_extended(func, selection, alloc, value, target, DEPTH)
}

/// Whether the register of the narrow `value` already holds its zero extension
/// to `to`. A caller extends an argument to 32 bits only, and leaves the upper
/// half of the register undefined.
pub(crate) fn same_bits_extended(
    func: &Function,
    selection: &crate::select::Selection,
    alloc: &crate::regalloc::Allocation,
    value: Value,
    to: Type,
    target: NarrowTarget,
) -> bool {
    zero_extended_narrow(func, selection, alloc, value, target)
        && (to != Type::I64 || !matches!(func.value_def(func.resolve(value)), ValueDef::Param(..)))
}

/// What a target guarantees about the bits above a narrow value.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum NarrowTarget {
    X86,
    Aarch64Linux,
    /// Apple's ABI makes the caller extend narrow arguments to 32 bits.
    Aarch64Darwin,
}

/// Whether the caller zero-extended the argument `value`. Only a `uext`
/// parameter of the C convention that arrives in an x register counts; the
/// registers are taken to run out as early as they can. Every call that
/// reaches such a function declares the same extension: the verifier compares
/// signatures within a module, and the ABI binds the callers outside it.
fn extended_argument(func: &Function, value: Value) -> bool {
    use keel_ir::{ArgExt, CallConv, Purpose};
    let ValueDef::Param(block, index) = func.value_def(value) else {
        return false;
    };
    let index = index as usize;
    func.sig.cc == CallConv::C
        && func.entry_block() == Some(block)
        && index < 8
        && func
            .sig
            .params
            .get(index)
            .is_some_and(|p| p.ext == ArgExt::Uext)
        && func.sig.params[..index]
            .iter()
            .all(|p| p.ty != Type::I128 && !matches!(p.purpose, Purpose::ByVal(_)))
}

fn zero_extended(
    func: &Function,
    selection: &crate::select::Selection,
    alloc: &crate::regalloc::Allocation,
    value: Value,
    target: NarrowTarget,
    depth: u32,
) -> bool {
    use crate::regalloc::{Loc, OperandKind, ValuePart};
    use keel_ir::BinaryOp;
    let value = func.resolve(value);
    let ty = func.value_type(value);
    let aarch64 = target != NarrowTarget::X86;
    let word = aarch64 && ty == Type::I32;
    if !word && !matches!(ty, Type::I8 | Type::I16) {
        return false;
    }
    if target == NarrowTarget::Aarch64Darwin && extended_argument(func, value) {
        return true;
    }
    let ValueDef::Result(inst, 0) = func.value_def(value) else {
        return false;
    };
    if selection.covered(inst) || selection.matches.contains_key(&inst) {
        return false;
    }
    let defined = alloc.operand_loc(
        alloc.edits.instruction_index(inst),
        ValuePart::low(value),
        OperandKind::Def,
    );
    let built = match defined {
        Some(Loc::Reg(_) | Loc::Stack(_)) => true,
        // AArch64 builds a constant the same way outside its definition.
        Some(Loc::Remat(_)) => aarch64 && matches!(func.inst_data(inst), InstData::Iconst { .. }),
        _ => false,
    };
    if !built {
        return false;
    }
    // A chain of compares that nothing fused with ends in CSET.
    if selection.owner(inst) == Some(crate::cover::Cover::Aarch64CompareChain) {
        return true;
    }
    matches!(
        func.inst_data(inst),
        InstData::Load {
            ty: Type::I8 | Type::I16,
            ..
        }
    ) || (word
        && matches!(
            func.inst_data(inst),
            InstData::Load { ty: Type::I32, .. }
                | InstData::Binary {
                    op: BinaryOp::And
                        | BinaryOp::Or
                        | BinaryOp::Xor
                        | BinaryOp::Iadd
                        | BinaryOp::Isub
                        | BinaryOp::Imul
                        | BinaryOp::Shl
                        | BinaryOp::Ushr
                        | BinaryOp::Sshr,
                    ..
                }
        ))
        || (aarch64
            && match *func.inst_data(inst) {
                // The AArch64 backend writes narrow constants zero-extended.
                InstData::Icmp { .. } | InstData::Fcmp { .. } | InstData::Iconst { .. } => true,
                InstData::Binary {
                    op: op @ (BinaryOp::And | BinaryOp::Or | BinaryOp::Xor),
                    args,
                } if depth > 0 => {
                    let extended = |v| match iconst(func, v) {
                        // A mask that only encodes with ones above its width
                        // does not keep the result extended.
                        Some(k) => {
                            let k = if ty == Type::I8 {
                                k as u8 as u64
                            } else {
                                k as u16 as u64
                            };
                            keel_asm_ir::aarch64::logical_immediate(k, 32).is_some()
                        }
                        None => zero_extended(func, selection, alloc, v, target, depth - 1),
                    };
                    if op == BinaryOp::And {
                        extended(args[0]) || extended(args[1])
                    } else {
                        extended(args[0]) && extended(args[1])
                    }
                }
                _ => false,
            })
}

/// A set of one function's values, as a dense membership table.
#[derive(Clone, Debug, Default)]
pub(crate) struct ValueSet {
    members: Vec<bool>,
}

impl ValueSet {
    #[inline]
    pub(crate) fn add_fold_candidates(&mut self, func: &Function, inst: Inst, data: &InstData) {
        if matches!(data, InstData::StackAddr { .. } | InstData::Iconst { .. })
            || null_input(func, data).is_some()
        {
            if self.members.is_empty() {
                self.members.resize(func.num_values(), false);
            }
            for &value in func.inst_results(inst) {
                self.members[value.index()] = true;
            }
        }
    }

    fn fold_candidates(func: &Function) -> Self {
        let mut values = Self::default();
        for (_, inst) in func.layout_insts() {
            values.add_fold_candidates(func, inst, func.inst_data(inst));
        }
        values
    }

    pub(crate) fn contains(&self, value: &Value) -> bool {
        self.members.get(value.index()).copied().unwrap_or(false)
    }

    #[cfg(test)]
    pub(crate) fn iter(&self) -> impl Iterator<Item = Value> + '_ {
        (self.members.iter().enumerate())
            .filter(|&(_, &m)| m)
            .map(|(i, _)| Value::new(i))
    }
}

/// The `stack_addr`, `iconst` and null pointer results every use of which is folded
/// into the instruction using it, by `folds`, which appends the operands an
/// instruction folds (each once per operand position).
pub(crate) fn folded_values(
    func: &Function,
    selection: &crate::select::Selection,
    candidates: ValueSet,
    folds: impl Fn(&InstData, &mut Vec<Value>),
) -> ValueSet {
    scan_folded_values(func, selection, candidates, folds, None)
}

/// What `folds` gave each instruction reading a `stack_addr` or `iconst`
/// result, those it already folded removed: the instruction and the range
/// of `values` holding them.
#[derive(Default)]
pub(crate) struct FoldRecord {
    pub(crate) insts: Vec<(keel_ir::Inst, u32, u32)>,
    pub(crate) values: Vec<Value>,
}

pub(crate) fn folded_values_recording(
    func: &Function,
    selection: &crate::select::Selection,
    folds: impl Fn(&InstData, &mut Vec<Value>),
    record: &mut FoldRecord,
) -> ValueSet {
    scan_folded_values(
        func,
        selection,
        ValueSet::fold_candidates(func),
        folds,
        Some(record),
    )
}

#[inline]
fn scan_folded_values(
    func: &Function,
    selection: &crate::select::Selection,
    ValueSet { mut members }: ValueSet,
    folds: impl Fn(&InstData, &mut Vec<Value>),
    mut record: Option<&mut FoldRecord>,
) -> ValueSet {
    if members.is_empty() {
        return ValueSet { members };
    }
    // Record uses of original candidates even if an earlier use needed the
    // value materialized. Without a record, only remaining members matter.
    let original_members = record.as_ref().map(|_| members.clone());
    let mut folded = Vec::new();
    for (_, inst) in func.layout_insts() {
        if selection.covered(inst) {
            continue;
        }
        let candidates = original_members.as_deref().unwrap_or(&members);
        let mut reads_candidate = false;
        selection.for_each_operand(func, inst, |v| {
            reads_candidate |= candidates[func.resolve(v).index()];
        });
        if !reads_candidate {
            continue;
        }
        folded.clear();
        if !selection.matches.contains_key(&inst) {
            folds(selection.folded_data(func, inst), &mut folded);
            selection.remaining_folds(func, inst, &mut folded);
        }
        if let Some(record) = record.as_deref_mut()
            && !folded.is_empty()
        {
            let start = record.values.len() as u32;
            record.values.extend_from_slice(&folded);
            record.insts.push((inst, start, record.values.len() as u32));
        }
        selection.for_each_operand(func, inst, |v| {
            let v = func.resolve(v);
            // Once any use needs materialization, other occurrences cannot
            // make this value folded. Leaving its own fold entries alone
            // does not affect matching any distinct operand value.
            if !members[v.index()] {
                return;
            }
            match folded.iter().position(|&f| f == v) {
                Some(i) => {
                    folded.swap_remove(i);
                }
                None => members[v.index()] = false,
            }
        });
    }
    ValueSet { members }
}

/// The `icmp` and `fcmp` results only used as the condition of the
/// `brif` right after them: the branch tests the flags of the compare
/// itself, a compare and a conditional branch, with no 0/1 value in between.
#[cfg(test)]
pub(crate) fn fused_compares(func: &Function) -> HashSet<Value> {
    fused_compare_pairs(
        func,
        &use_counts(func),
        CompareSpan::Adjacent,
        |_| false,
        |_| false,
    )
    .into_iter()
    .map(|(value, _, _)| value)
    .collect()
}

/// Where use counts saturate: selection needs exact counts below it.
pub(crate) const MAX_USES: u8 = 4;

/// Machine-relevant IR operand occurrences, saturated at [`MAX_USES`]. Lifetime-marker addresses
/// require no machine value and do not prevent address folding.
/// Targets count them while finding [`crate::kinds::InstKinds`].
pub(crate) fn use_counts(func: &Function) -> Vec<u8> {
    let mut uses = vec![0u8; func.num_values()];
    for (_, inst) in func.layout_insts() {
        if func.inst_data(inst).is_lifetime_marker() {
            continue;
        }
        func.inst_data(inst).for_each_operand(|v| {
            let count = &mut uses[func.resolve(v).index()];
            *count = (*count + 1).min(MAX_USES);
        });
    }
    uses
}

/// A scalar computation that AArch64 may run before a compare it follows.
fn delayable(func: &Function, inst: Inst) -> bool {
    func.inst_results(inst)
        .iter()
        .all(|&v| func.value_type(v) == Type::Ptr || func.value_type(v).bytes() <= Some(8))
        && match *func.inst_data(inst) {
            InstData::Iconst { .. }
            | InstData::StackAddr { .. }
            | InstData::Convert { .. }
            | InstData::Select { .. } => true,
            InstData::Binary { op, .. } => matches!(
                op,
                BinaryOp::Iadd
                    | BinaryOp::Isub
                    | BinaryOp::Imul
                    | BinaryOp::And
                    | BinaryOp::Or
                    | BinaryOp::Xor
                    | BinaryOp::Shl
                    | BinaryOp::Ushr
                    | BinaryOp::Sshr
                    | BinaryOp::Ptradd
            ),
            _ => false,
        }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompareSpan {
    Adjacent,
    /// One stack address or scalar integer constant before the branch.
    X86Setup,
    LifetimeMarkers,
    /// Delay exact-width compares over at most eight tiny pure definitions.
    Aarch64,
}

/// `uses` are [`use_counts`]: only zero, one, or multiple raw IR uses matter.
pub(crate) fn fused_compare_pairs(
    func: &Function,
    uses: &[u8],
    span: CompareSpan,
    is_chain: impl Fn(keel_ir::Inst) -> bool,
    can_delay: impl Fn(keel_ir::Inst) -> bool,
) -> Vec<(Value, keel_ir::Inst, keel_ir::Inst)> {
    let limit = match span {
        CompareSpan::Adjacent => 1,
        CompareSpan::X86Setup => 2,
        CompareSpan::LifetimeMarkers => 5,
        CompareSpan::Aarch64 => 9,
    };
    let loc = |inst| func.inst_loc(inst).map(|loc| (loc.file, loc.line));
    let mut candidates = Vec::new();
    for block in func.blocks() {
        // A conditional branch ends its block. Look for the condition's
        // producer in the bounded suffix that could have reached it.
        let Some((&branch, preceding)) = func.block_insts(block).split_last() else {
            continue;
        };
        let InstData::Brif { cond, .. } = *func.inst_data(branch) else {
            continue;
        };
        let result = func.resolve(cond);
        let ValueDef::Result(compare, 0) = func.value_def(result) else {
            continue;
        };
        if uses[result.index()] != 1 {
            continue;
        }
        let Some(gap) = preceding
            .iter()
            .rev()
            .take(limit)
            .position(|&i| i == compare)
        else {
            continue;
        };
        let arm = span == CompareSpan::Aarch64;
        let exact_width = match *func.inst_data(compare) {
            InstData::Icmp { args, .. } => match func.value_type(func.resolve(args[0])) {
                Type::I128 => continue,
                Type::I64 => true,
                // A required frame takes a GPR away from the fused
                // operands. Avoid materializing the condition there.
                Type::I32 => span != CompareSpan::LifetimeMarkers || func.attrs.frame_pointer,
                _ => arm,
            },
            InstData::Fcmp { .. } => arm,
            _ if is_chain(compare) => true,
            _ => continue,
        };
        if gap == 0 {
            candidates.push((result, compare, branch));
            continue;
        }
        if !exact_width {
            continue;
        }
        let between = &preceding[preceding.len() - gap..];
        let same_line = loc(branch) == loc(compare);
        // Delaying a compare must preserve the allowed intervening work
        // and any independently located source lines.
        let allowed_gap = match span {
            CompareSpan::Adjacent => false,
            CompareSpan::X86Setup => {
                let setup = between[0];
                match func.inst_data(setup) {
                    InstData::StackAddr { .. } => true,
                    InstData::Iconst {
                        ty: Type::I8 | Type::I16 | Type::I32 | Type::I64,
                        ..
                    } => same_line && loc(setup) == loc(compare) && can_delay(compare),
                    _ => false,
                }
            }
            CompareSpan::LifetimeMarkers => {
                same_line
                    && can_delay(compare)
                    && between.iter().all(|&inst| {
                        func.inst_data(inst).is_lifetime_marker()
                            && (loc(inst).is_none() || loc(inst) == loc(compare))
                    })
            }
            CompareSpan::Aarch64 => {
                same_line
                    && between
                        .iter()
                        .all(|&inst| loc(inst) == loc(compare) && delayable(func, inst))
            }
        };
        if allowed_gap {
            candidates.push((result, compare, branch));
        }
    }
    candidates
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::select::Selection;
    use keel_ir::fxhash::FxHashMap as HashMap;

    fn function(source: &str) -> Function {
        let module = keel_ir::parse(source).unwrap();
        keel_ir::verify_module(&module).unwrap();
        module.functions.into_iter().next().unwrap()
    }

    fn immediates(func: &Function, data: &InstData) -> Vec<Value> {
        match *data {
            InstData::Binary { args, .. } if iconst(func, args[1]).is_some() => vec![args[1]],
            _ => vec![],
        }
    }

    // Former hash-based analysis, before optional allocation operand filtering
    // (where it had a double-subtraction bug).
    fn reference_folded(func: &Function, selection: &Selection) -> HashSet<Value> {
        let mut values = HashSet::default();
        let mut unfolded = HashSet::default();
        for (_, inst) in func.layout_insts() {
            let data = func.inst_data(inst);
            if matches!(data, InstData::StackAddr { .. } | InstData::Iconst { .. }) {
                values.extend(func.inst_results(inst).iter().copied());
            }
            let mut folds: Vec<_> = if selection.matches.contains_key(&inst) {
                vec![]
            } else {
                immediates(func, data)
                    .into_iter()
                    .map(|v| func.resolve(v))
                    .collect()
            };
            selection.for_each_operand(func, inst, |v| {
                let v = func.resolve(v);
                if let Some(i) = folds.iter().position(|&f| f == v) {
                    folds.swap_remove(i);
                } else {
                    unfolded.insert(v);
                }
            });
        }
        values.retain(|v| !unfolded.contains(v));
        values
    }

    #[test]
    fn dense_folding_matches_hash_analysis_with_aliases_and_selected_leaves() {
        let mut func = function(
            "func @f(i64) -> i64 {
block0(v0: i64):
 v1 = iconst.i64 7
 v2 = iconst.i64 9
 v3 = iadd v1, v1
 v4 = imul v0, v2
 v5 = iadd v3, v4
 return v5
}",
        );
        let constants: Vec<_> = func
            .layout_insts()
            .filter(|&(_, inst)| matches!(func.inst_data(inst), InstData::Iconst { .. }))
            .map(|(_, inst)| func.inst_results(inst)[0])
            .collect();
        for alias in [false, true] {
            if alias {
                func.replace_all_uses(constants[1], constants[0]);
            }
            for target in [crate::select::Target::Aarch64, crate::select::Target::X86] {
                for selection in [Selection::default(), Selection::compute(&func, target)] {
                    assert_eq!(
                        folded_values(
                            &func,
                            &selection,
                            ValueSet::fold_candidates(&func),
                            |data, out| { out.extend(immediates(&func, data)) }
                        )
                        .iter()
                        .collect::<HashSet<_>>(),
                        reference_folded(&func, &selection)
                    );
                }
            }
        }
    }

    #[test]
    fn allocation_folds_are_not_applied_twice_and_later_addresses_still_fold() {
        let func = function(
            "func @f() -> i64 {
 ss0 = stack_slot 8, align 8
block0:
 v0 = iconst.i64 7
 v1 = iadd v0, v0
 v2 = stack_addr ss0
 v3 = load.i64 v2
 v4 = iadd v1, v3
 return v4
}",
        );
        let insts: Vec<_> = func.layout_insts().map(|(_, inst)| inst).collect();
        let constant = func.inst_results(insts[0])[0];
        let address = func.inst_results(insts[2])[0];
        let mut selection = Selection::default();
        for _ in 0..2 {
            selection.fold_operands(&func, |data| immediates(&func, data));
            assert_eq!(selection.operands(&func, insts[1]), vec![constant]);
            let folded = folded_values(
                &func,
                &selection,
                ValueSet::fold_candidates(&func),
                |data, out| match *data {
                    InstData::Load { addr, .. } => out.push(addr),
                    _ => out.extend(immediates(&func, data)),
                },
            );
            assert_eq!(
                folded.iter().collect::<HashSet<_>>(),
                HashSet::from_iter([address])
            );
        }
    }

    /// A select that folds its constant arm, fused with a compare of the
    /// input against `right`. `reader` is a select that reads the flags of
    /// the first.
    fn fused_select(right: &str, reader: &str) -> (Function, Selection) {
        let func = function(&format!(
            "func @f(i64) -> i64 {{
block0(v0: i64):
 v1 = iconst.i64 -1
 v2 = icmp.sge v0, {right}
 v3 = select v2, v0, v1
{reader} return v3
}}"
        ));
        let mut selection = Selection::default();
        selection.fold_operands(&func, |data| select_arm(&func, data));
        selection.fuse_aarch64_selects(&func, |_| vec![], &use_counts(&func));
        (func, selection)
    }

    fn select_arm(func: &Function, data: &InstData) -> Vec<Value> {
        match *data {
            InstData::Select { args } if iconst(func, args[2]).is_some() => vec![args[2]],
            _ => vec![],
        }
    }

    #[test]
    fn a_fold_applied_before_compare_fusion_is_not_credited_to_another_operand() {
        // The constant has one more reader besides the folded arm: the
        // compare, or a second select that takes its other arm from a
        // register.
        for (right, reader) in [
            ("v1", ""),
            ("v0", " v4 = select v2, v1, v1\n v5 = iadd v3, v4\n"),
        ] {
            let (func, selection) = fused_select(right, reader);
            let insts: Vec<_> = func.layout_insts().map(|(_, inst)| inst).collect();
            let [input, constant] = [0, 1].map(Value::new);
            assert!(selection.covered(insts[1]), "the compare is fused");
            // The kept arm and the compare's two leaves. The folded arm is
            // gone, and a read of the constant by the compare is not.
            let right = if right == "v1" { constant } else { input };
            assert_eq!(
                selection.operands(&func, insts[2]),
                vec![input, input, right]
            );
            if !reader.is_empty() {
                assert_eq!(selection.operands(&func, insts[3]), vec![constant]);
            }
            let folded = folded_values(
                &func,
                &selection,
                ValueSet::fold_candidates(&func),
                |data, out| out.extend(select_arm(&func, data)),
            );
            assert!(!folded.contains(&constant), "{reader:?}");
        }
    }

    #[test]
    fn covered_instructions_do_not_call_target_folding() {
        let func = function(
            "func @f() -> i64 {
block0:
 v0 = iconst.i64 7
 v1 = iadd v0, v0
 return v0
}",
        );
        let mut selection = Selection::default();
        let binary = func
            .layout_insts()
            .find_map(|(_, inst)| {
                matches!(func.inst_data(inst), InstData::Binary { .. }).then_some(inst)
            })
            .unwrap();
        selection.cover(binary);
        folded_values(
            &func,
            &selection,
            ValueSet::fold_candidates(&func),
            |data, _| {
                assert!(!matches!(data, InstData::Binary { .. }));
            },
        );
    }

    fn reference_compares(func: &Function) -> HashSet<Value> {
        let mut uses = HashMap::<Value, usize>::default();
        let mut candidates = HashSet::default();
        for block in func.blocks() {
            let insts = func.block_insts(block);
            for (i, &inst) in insts.iter().enumerate() {
                let data = func.inst_data(inst);
                data.for_each_operand(|v| *uses.entry(func.resolve(v)).or_default() += 1);
                let compare = match *data {
                    InstData::Icmp { args, .. } => {
                        func.value_type(func.resolve(args[0])) != Type::I128
                    }
                    InstData::Fcmp { .. } => true,
                    _ => false,
                };
                if compare
                    && let Some(&next) = insts.get(i + 1)
                    && let InstData::Brif { cond, .. } = func.inst_data(next)
                {
                    let result = func.inst_results(inst)[0];
                    if func.resolve(*cond) == result {
                        candidates.insert(result);
                    }
                }
            }
        }
        candidates.retain(|v| uses.get(v) == Some(&1));
        candidates
    }

    #[test]
    fn saturated_compare_counts_match_raw_use_analysis() {
        for ty in ["i64", "i128", "f64"] {
            for extra in ["", "v3 = uext.i64 v2\n", "v3 = and v2, v2\n"] {
                let compare = if ty == "f64" { "fcmp.eq" } else { "icmp.eq" };
                let source = format!(
                    "func @f({ty}, {ty}) -> i64 {{
block0(v0: {ty}, v1: {ty}):
 v2 = {compare} v0, v1
 {extra}brif v2, block1, block2
block1:
 v4 = iconst.i64 1
 return v4
block2:
 v5 = iconst.i64 0
 return v5
}}"
                );
                let func = function(&source);
                assert_eq!(fused_compares(&func), reference_compares(&func));
                assert_eq!(
                    fused_compares(&func).len(),
                    usize::from(extra.is_empty() && ty != "i128")
                );
            }
        }
    }

    #[test]
    fn compare_branch_arguments_and_aliases_count_as_raw_uses() {
        let mut func = function(
            "func @f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
 v2 = icmp.eq v0, v1
 v3 = icmp.ne v0, v1
 brif v3, block1(v2), block2
block1(v4: i8):
 v5 = uext.i64 v4
 return v5
block2:
 v6 = iconst.i64 0
 return v6
}",
        );
        let compares: Vec<_> = func
            .layout_insts()
            .filter(|&(_, inst)| matches!(func.inst_data(inst), InstData::Icmp { .. }))
            .map(|(_, inst)| func.inst_results(inst)[0])
            .collect();
        assert_eq!(fused_compares(&func), HashSet::from_iter([compares[1]]));
        // The branch condition and its edge argument now resolve to the same
        // adjacent comparison: two reads, so materialize the comparison.
        func.replace_all_uses(compares[0], compares[1]);
        assert_eq!(fused_compares(&func), reference_compares(&func));
        assert!(fused_compares(&func).is_empty());
    }

    fn aarch64_compare_pairs_of(func: &Function) -> Vec<(Value, keel_ir::Inst, keel_ir::Inst)> {
        fused_compare_pairs(
            func,
            &use_counts(func),
            CompareSpan::Aarch64,
            |_| false,
            |_| false,
        )
    }

    fn span_source(ty: &str, gap: &str, compare: &str, edge: &str) -> String {
        format!(
            "func @f({ty}, {ty}) -> {ty} {{
block0(v0: {ty}, v1: {ty}):
 v2 = {compare} v0, v1
 {gap}
 brif v2, block1({edge}), block2
block1(v20: {ty}):
 return v20
block2:
 return v1
}}"
        )
    }

    #[test]
    fn arm_bounded_span_transfers_duplicate_uses_to_branch() {
        let func = function(&span_source("i64", "v3 = iconst.i64 7", "icmp.eq", "v0"));
        assert!(
            fused_compare_pairs(
                &func,
                &use_counts(&func),
                CompareSpan::Adjacent,
                |_| false,
                |_| false
            )
            .is_empty()
        );
        let pairs = aarch64_compare_pairs_of(&func);
        assert_eq!(pairs.len(), 1);
        let (cond, compare, branch) = pairs[0];
        let mut selection = Selection::default();
        assert_eq!(
            selection.fuse_compares(&func, |_| vec![], &use_counts(&func), CompareSpan::Aarch64),
            HashSet::from_iter([cond])
        );
        assert!(selection.covered(compare));
        // One edge argument plus both comparison operand occurrences. The
        // old comparison no longer reads any operands at allocation time.
        assert!(selection.operands(&func, compare).is_empty());
        let leaves = selection.operands(&func, branch);
        assert_eq!(leaves.len(), 3);
        assert_eq!(leaves[0], leaves[1]);
        assert_ne!(leaves[1], leaves[2]);

        let mut aliases = func.clone();
        aliases.replace_all_uses(leaves[2], leaves[1]);
        let mut selection = Selection::default();
        selection.fuse_compares(
            &aliases,
            |_| vec![],
            &use_counts(&aliases),
            CompareSpan::Aarch64,
        );
        assert_eq!(selection.operands(&aliases, branch), vec![leaves[1]; 3]);
    }

    #[test]
    fn x86_compare_crosses_only_one_stack_address_or_constant() {
        let pairs = |source: &str, span, can_delay| {
            let func = function(source);
            fused_compare_pairs(&func, &use_counts(&func), span, |_| false, |_| can_delay).len()
        };
        let stack = span_source("i64", "v3 = stack_addr ss0", "icmp.eq", "v0")
            .replace("{\nblock0", "{\n ss0 = stack_slot 8, align 8\nblock0");
        let setup = CompareSpan::X86Setup;
        assert_eq!(pairs(&stack, CompareSpan::Adjacent, false), 0);
        assert_eq!(pairs(&stack, setup, false), 1);
        let two = stack.replace(" brif", " v4 = stack_addr ss0\n brif");
        assert_eq!(pairs(&two, setup, true), 0);

        let constant = span_source("i32", "v3 = iconst.i32 0", "icmp.eq", "v3");
        assert_eq!(pairs(&constant, CompareSpan::Adjacent, true), 0);
        assert_eq!(pairs(&constant, setup, true), 1);
        assert_eq!(pairs(&constant, setup, false), 0);
        let arithmetic = constant.replace("iconst.i32 0", "iadd v0, v1");
        assert_eq!(pairs(&arithmetic, setup, true), 0);
    }

    #[test]
    fn arm_spans_reject_nonwhitelist_work_bounds_and_multiuse_booleans() {
        let constants = |n| {
            (0..n)
                .map(|i| format!("v{} = iconst.i64 7\n", i + 3))
                .collect::<String>()
        };
        for gap in ["v3 = udiv v0, v1", &constants(9), "v3 = uext.i64 v2"] {
            let func = function(&span_source("i64", gap, "icmp.eq", "v0"));
            assert!(aarch64_compare_pairs_of(&func).is_empty(), "{gap}");
        }
        let pairs = |ty, gap: &str, compare| {
            aarch64_compare_pairs_of(&function(&span_source(ty, gap, compare, "v0"))).len()
        };
        for (ty, compare, fused) in [
            ("i8", "icmp.eq", 1),
            ("i16", "icmp.eq", 1),
            ("i128", "icmp.eq", 0),
            ("f64", "fcmp.eq", 1),
        ] {
            assert_eq!(pairs(ty, "v3 = iconst.i64 7", compare), fused, "{ty}");
        }
        assert_eq!(pairs("i64", "v3 = iadd v0, v1", "icmp.eq"), 1);
        for n in 1..=8 {
            assert_eq!(pairs("i64", &constants(n), "icmp.eq"), 1, "{n}");
        }
    }

    #[test]
    fn compare_spans_preserve_explicit_source_lines() {
        use keel_ir::{SourceFile, SourceLoc};
        let mut func = function(&span_source("i64", "v3 = iconst.i64 7", "icmp.eq", "v0"));
        let insts = func.block_insts(func.entry_block().unwrap()).to_vec();
        let loc = SourceLoc {
            file: SourceFile::new(0),
            line: 10,
            col: 1,
            scope: None,
        };
        for &inst in &insts {
            func.set_inst_loc(inst, Some(loc));
        }
        for span in [CompareSpan::X86Setup, CompareSpan::Aarch64] {
            let pairs =
                |f: &Function| fused_compare_pairs(f, &use_counts(f), span, |_| false, |_| true);
            assert_eq!(pairs(&func).len(), 1);
            for index in [1, 2] {
                func.set_inst_loc(insts[index], Some(SourceLoc { line: 11, ..loc }));
                assert!(pairs(&func).is_empty());
                func.set_inst_loc(insts[index], Some(loc));
            }
            func.set_inst_loc(insts[1], None);
            assert!(pairs(&func).is_empty());
            func.set_inst_loc(insts[1], Some(loc));
        }
    }
}
