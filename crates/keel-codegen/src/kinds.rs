//! Which kinds of instruction a function contains, found in one walk. Most
//! target covers and frame checks look for rare instructions; testing this
//! summary first skips their own whole-function scans. The same walk
//! gathers what frame layout reads from the instructions.
use std::cell::OnceCell;

use keel_ir::fxhash::FxHashSet;
use keel_ir::{
    BinaryOp, ConvertOp, EntityRef, Function, Inst, InstData, Intrinsic, OverflowOp, Type, UnaryOp,
    Value, VectorType,
};

use crate::stack_frame::SlotUses;

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct InstKinds {
    pub inline_asm: bool,
    pub landing_pad: bool,
    pub eh_typeid: bool,
    /// `call`, `call_indirect` or `invoke`.
    pub call: bool,
    /// `return_call` or `return_call_indirect`.
    pub return_call: bool,
    pub intrinsic: bool,
    pub stack_alloc: bool,
    pub symbol_addr: bool,
    /// `umulhi`/`smulhi` or overflowing `umul`/`smul`.
    pub high_multiply: bool,
    pub uadd_overflow: bool,
    pub select: bool,
    pub ptradd: bool,
    /// `icmp` or `fcmp`.
    pub compare: bool,
    pub brif: bool,
    pub trailing_zeros: bool,
    pub atomic_cas: bool,
    /// Any atomic load, store, read-modify-write or compare-and-swap.
    pub atomic: bool,
    pub float_constant: bool,
    /// An extension to `i128`, or a truncation from it.
    pub wide_convert: bool,
    /// `fnearest`, `ffloor`, `fceil` or `ftrunc`.
    pub rounding: bool,
    pub vector_splat: bool,
    pub vector_mul: bool,
    pub vector_icmp: bool,
    pub vector_select: bool,
    pub vector_bnot: bool,
    /// `swiden_low` or `uwiden_low`.
    pub widen_low: bool,
    pub signed_widen_low_i64x2: bool,
    pub fma: bool,
    pub aggregate_va_arg: bool,
}

impl InstKinds {
    /// The kinds, and in the same walk the machine-relevant IR use counts of
    /// [`crate::fold::use_counts`], the calls and the slot uses of frame
    /// layout.
    fn walk(
        func: &Function,
        fold_candidates: &mut crate::fold::ValueSet,
    ) -> (Self, Vec<u8>, Vec<Inst>, SlotUses) {
        let mut kinds = Self::default();
        let mut uses = vec![0u8; func.num_values()];
        let mut calls = Vec::new();
        let mut slots = SlotUses::new(func);
        let mut first_inst_point = 1;
        for block in func.blocks() {
            let insts = func.block_insts(block);
            for (index, &inst) in insts.iter().enumerate() {
                let data = func.inst_data(inst);
                fold_candidates.add_fold_candidates(func, inst, data);
                if let InstData::Intrinsic {
                    id: id @ (Intrinsic::LifetimeStart | Intrinsic::LifetimeEnd),
                    ..
                } = *data
                {
                    if let Some(slot) = func.lifetime_marker_slot(inst) {
                        slots.mark(
                            slot,
                            block,
                            first_inst_point + index,
                            id == Intrinsic::LifetimeStart,
                        );
                    }
                } else {
                    if data.call_args().is_some() {
                        calls.push(inst);
                    }
                    visit(&mut kinds, func, data, &mut uses, &mut slots);
                }
            }
            first_inst_point += insts.len() + 1;
        }
        (kinds, uses, calls, slots)
    }
}

#[inline]
fn visit(
    kinds: &mut InstKinds,
    func: &Function,
    data: &InstData,
    uses: &mut [u8],
    slots: &mut SlotUses,
) {
    data.for_each_operand(|v| {
        let count = &mut uses[func.resolve(v).index()];
        *count = (*count + 1).min(crate::fold::MAX_USES);
    });
    match data {
        InstData::StackAddr { slot } => slots.address(*slot),
        InstData::AggregateVaArg { home, .. } => {
            kinds.aggregate_va_arg = true;
            slots.va_arg_home(*home);
        }
        InstData::InlineAsm { .. } => kinds.inline_asm = true,
        InstData::Overflow {
            op: OverflowOp::Uadd,
            ..
        } => kinds.uadd_overflow = true,
        InstData::LandingPad { .. } => kinds.landing_pad = true,
        InstData::EhTypeid { .. } => kinds.eh_typeid = true,
        InstData::Call { func: callee, .. } | InstData::Invoke { func: callee, .. } => {
            kinds.call = true;
            slots.call(func.callee(*callee).sig.returns_twice);
        }
        InstData::CallIndirect { sig, .. } => {
            kinds.call = true;
            slots.call(func.signature(*sig).returns_twice);
        }
        InstData::ReturnCall { .. } | InstData::ReturnCallIndirect { .. } => {
            kinds.return_call = true
        }
        InstData::Intrinsic { id, .. } => {
            kinds.intrinsic = true;
            kinds.stack_alloc |= *id == Intrinsic::StackAlloc;
        }
        InstData::X86RflagsRegion { .. } => kinds.intrinsic = true,
        InstData::SymbolAddr { .. } => kinds.symbol_addr = true,
        InstData::Binary {
            op: BinaryOp::Umulhi | BinaryOp::Smulhi,
            ..
        }
        | InstData::Overflow {
            op: OverflowOp::Umul | OverflowOp::Smul,
            ..
        } => kinds.high_multiply = true,
        InstData::Binary {
            op: BinaryOp::Ptradd,
            ..
        } => kinds.ptradd = true,
        InstData::Select { .. } => kinds.select = true,
        InstData::Icmp { .. } | InstData::Fcmp { .. } => kinds.compare = true,
        InstData::Brif { .. } => kinds.brif = true,
        InstData::Unary {
            op: UnaryOp::Ctz, ..
        } => kinds.trailing_zeros = true,
        InstData::AtomicCas { .. } => {
            kinds.atomic_cas = true;
            kinds.atomic = true;
        }
        InstData::AtomicLoad { .. } | InstData::AtomicStore { .. } | InstData::AtomicRmw { .. } => {
            kinds.atomic = true
        }
        InstData::Unary {
            op: UnaryOp::Fnearest | UnaryOp::Ffloor | UnaryOp::Fceil | UnaryOp::Ftrunc,
            ..
        } => kinds.rounding = true,
        InstData::VectorSplat { .. } => kinds.vector_splat = true,
        InstData::VectorBinary {
            op: keel_ir::VectorBinaryOp::Imul,
            ..
        } => kinds.vector_mul = true,
        InstData::VectorIcmp { .. } => kinds.vector_icmp = true,
        InstData::VectorSelect { .. } => kinds.vector_select = true,
        InstData::VectorUnary {
            op: UnaryOp::Bnot, ..
        } => kinds.vector_bnot = true,
        InstData::Convert {
            op: op @ (ConvertOp::SwidenLow | ConvertOp::UwidenLow),
            ty,
            ..
        } => {
            kinds.widen_low = true;
            kinds.signed_widen_low_i64x2 |=
                *op == ConvertOp::SwidenLow && *ty == Type::Vector(VectorType::I64x2);
        }
        InstData::Convert { ty: Type::I128, .. } => kinds.wide_convert = true,
        InstData::Convert {
            op: ConvertOp::Trunc,
            arg,
            ..
        } => kinds.wide_convert |= func.value_type(func.resolve(*arg)) == Type::I128,
        InstData::Fma { .. } => kinds.fma = true,
        InstData::Fconst { .. } => kinds.float_constant = true,
        _ => {}
    }
}

/// The flags of compare-and-swaps that nothing uses, given `facts`. They
/// get no location: a lowering computes a flag only when it has one.
pub(crate) fn unused_cas_flags(facts: &FunctionFacts<'_>) -> FxHashSet<Value> {
    if !facts.kinds.atomic_cas {
        return FxHashSet::default();
    }
    let func = facts.func;
    func.layout_insts()
        .filter(|&(_, i)| matches!(func.inst_data(i), InstData::AtomicCas { .. }))
        .map(|(_, i)| func.inst_results(i)[1])
        .filter(|flag| facts.machine_uses[flag.index()] == 0)
        .collect()
}

/// Immutable facts shared by the target selectors for one function.
/// Machine uses omit lifetime markers and saturate at two; raw uses
/// include every operand and saturate at 255. Raw counts are only prepared
/// when a vector-cover candidate requests them.
pub(crate) struct FunctionFacts<'a> {
    pub func: &'a Function,
    pub kinds: InstKinds,
    pub machine_uses: Vec<u8>,
    /// The calls, invokes and tail calls, in layout order.
    pub calls: Vec<Inst>,
    pub slots: SlotUses,
    pub fold_candidates: crate::fold::ValueSet,
    raw_uses: OnceCell<Vec<u8>>,
}

impl<'a> FunctionFacts<'a> {
    pub fn new(func: &'a Function) -> Self {
        let mut fold_candidates = crate::fold::ValueSet::default();
        let (kinds, machine_uses, calls, slots) = InstKinds::walk(func, &mut fold_candidates);
        Self {
            func,
            kinds,
            machine_uses,
            calls,
            slots,
            fold_candidates,
            raw_uses: OnceCell::new(),
        }
    }

    pub fn raw_uses(&self) -> &[u8] {
        self.raw_uses.get_or_init(|| {
            let mut uses = vec![0u8; self.func.num_values()];
            for (_, inst) in self.func.layout_insts() {
                self.func.inst_data(inst).for_each_operand(|v| {
                    let count = &mut uses[self.func.resolve(v).index()];
                    *count = count.saturating_add(1);
                });
            }
            uses
        })
    }

    pub fn tail_calls(
        &self,
    ) -> impl Iterator<Item = (Inst, &'a keel_ir::CallArgs, &'a keel_ir::Signature)> + '_ {
        let func = self.func;
        let calls = if self.kinds.return_call {
            self.calls.as_slice()
        } else {
            &[]
        };
        calls
            .iter()
            .copied()
            .filter_map(move |inst| match func.inst_data(inst) {
                InstData::ReturnCall { .. } | InstData::ReturnCallIndirect { .. } => {
                    let (args, sig) =
                        crate::lowering::call_operands(func, inst).expect("tail call operands");
                    Some((inst, args, sig))
                }
                _ => None,
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operand_policies_preserve_aliases_lifetimes_multiplicity_and_saturation() {
        let arguments = vec!["v5"; 260].join(", ");
        let source = format!(
            "decl @sink(i64, ...)
func @f(ptr, ptr, i64) -> i64 {{
block0(v0: ptr, v1: ptr, v2: i64):
 v3 = ptradd v0, v2
 intrinsic lifetime_start(v3)
 v4 = load.i64 v3
 v5 = iadd v4, v4
 intrinsic lifetime_end(v3)
 call @sink({arguments})
 return v5
}}"
        );
        let mut module = keel_ir::parse(&source).unwrap();
        let f = &mut module.functions[0];
        let entry = f.entry_block().unwrap();
        let alias = f.block_insts(entry)[0];
        let old = f.first_result(alias);
        let target = f.block_params(entry)[1];
        f.replace_all_uses(old, target);
        let facts = FunctionFacts::new(f);
        assert!(facts.raw_uses.get().is_none());
        assert_eq!(facts.machine_uses[target.index()], 1);
        assert_eq!(facts.machine_uses[old.index()], 0);
        // The same operand appearing twice is two machine uses.
        let load = f.block_insts(entry)[2];
        let add = f.block_insts(entry)[3];
        assert_eq!(facts.machine_uses[f.first_result(load).index()], 2);
        assert_eq!(
            facts.machine_uses[f.first_result(add).index()],
            crate::fold::MAX_USES
        );
        let raw = facts.raw_uses();
        assert_eq!(raw[target.index()], 3);
        assert_eq!(raw[old.index()], 0);
        assert_eq!(raw[f.first_result(load).index()], 2);
        assert_eq!(raw[f.first_result(add).index()], 255);
        assert!(std::ptr::eq(raw.as_ptr(), facts.raw_uses().as_ptr()));
    }

    #[test]
    fn duplicate_branch_arguments_count_as_separate_occurrences() {
        let m = keel_ir::parse(
            "func @f(i64) -> i64 {
block0(v0: i64):
 jump block1(v0, v0)
block1(v1: i64, v2: i64):
 return v1
}",
        )
        .unwrap();
        keel_ir::verify_module(&m).unwrap();
        let facts = FunctionFacts::new(&m.functions[0]);
        assert_eq!(facts.machine_uses, [2, 1, 0]);
        assert_eq!(facts.raw_uses(), [2, 1, 0]);
    }

    #[test]
    fn noncandidate_vector_covers_leave_raw_counts_unprepared() {
        let m = keel_ir::parse(
            "func @f() {
block0:
 return
}",
        )
        .unwrap();
        let facts = FunctionFacts::new(&m.functions[0]);
        let mut selection = crate::select::Selection::default();
        assert!(
            crate::absolute::select(&facts, &mut selection, crate::absolute::Kind::Packed)
                .is_empty()
        );
        assert!(facts.raw_uses.get().is_none());
    }
}
