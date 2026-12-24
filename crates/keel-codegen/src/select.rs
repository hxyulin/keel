//! Tree patterns matched against the SSA DAG before register allocation.
//! Tree covers consume single-use nodes in a block. Memory covers preserve
//! the original access position and width, and may consume shared address
//! calculations when every use can encode them. Leaves are live at the root.
use crate::cover::{Cover, CoverSet};
use crate::regalloc::{Constraint, OperandKind, ValuePart};
use keel_asm_ir::x86::Opcode;
use keel_ir::fxhash::{FxHashMap as HashMap, FxHashSet as HashSet};
use keel_ir::{
    BinaryOp, ConvertOp, EntityRef, Function, Inst, InstData, IntCC, Type, UnaryOp, Value, ValueDef,
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Target {
    Aarch64,
    X86,
}
#[derive(Clone, Copy, Debug)]
pub enum Machine {
    /// AArch64 scalar rotation with its masked right-rotation count.
    RorImmediate {
        amount: u8,
    },
    Madd,
    Msub,
    ShiftAdd,
    ShiftRightAdd,
    ShiftSub,
    ShiftAnd,
    ShiftOr,
    ShiftXor,
    RotateXor,
    Bic,
    Lea,
    /// X86-only modular x * 3 + signed disp32, with one allocated input.
    LeaMul3 {
        displacement: i32,
    },
    Bfi {
        lsb: u8,
    },
    /// AArch64-only, exact-width unsigned bitfield extraction.
    Ubfx {
        lsb: u8,
        width: u8,
    },
}
struct Rule {
    target: Target,
    root: BinaryOp,
    child: BinaryOp,
    machine: Machine,
    commute: bool,
}
include!(concat!(env!("OUT_DIR"), "/patterns.rs"));

#[derive(Clone, Debug)]
pub struct Match {
    pub machine: Machine,
    pub args: Vec<Value>,
    pub shift: u8,
}

/// Tree matches by root instruction: dense indices, so the operand walks of
/// every allocation pass test an instruction without hashing it.
#[derive(Default, Debug)]
pub struct InstMatches {
    indices: Vec<u32>,
    entries: Vec<(Inst, Match)>,
}
impl InstMatches {
    pub fn get(&self, inst: &Inst) -> Option<&Match> {
        let index = *self.indices.get(inst.index())?;
        (index != u32::MAX).then(|| &self.entries[index as usize].1)
    }
    pub fn contains_key(&self, inst: &Inst) -> bool {
        self.indices
            .get(inst.index())
            .is_some_and(|&index| index != u32::MAX)
    }
    /// Sets the match of `inst`, returning the one it replaces.
    pub fn insert(&mut self, inst: Inst, matched: Match) -> Option<Match> {
        if self.indices.len() <= inst.index() {
            self.indices.resize(inst.index() + 1, u32::MAX);
        }
        let index = &mut self.indices[inst.index()];
        if *index == u32::MAX {
            *index = self.entries.len() as u32;
            self.entries.push((inst, matched));
            None
        } else {
            Some(std::mem::replace(
                &mut self.entries[*index as usize].1,
                matched,
            ))
        }
    }
    /// The matches, in the order of their first insertion.
    pub fn values(&self) -> impl Iterator<Item = &Match> {
        self.entries.iter().map(|(_, matched)| matched)
    }
}
impl std::ops::Index<&Inst> for InstMatches {
    type Output = Match;

    fn index(&self, inst: &Inst) -> &Match {
        self.get(inst).expect("instruction has no tree match")
    }
}

/// Exact 64-bit modular address arithmetic, evaluated at the memory access.
#[derive(Clone, Copy, Debug)]
pub(crate) struct IndexedAddress {
    pub base: Value,
    pub index: Value,
    pub shift: u8,
    /// X86 only: a signed displacement added to the base and scaled index.
    pub displacement: i32,
    /// AArch64 only: `index` is an i32 that the access sign-extends (`true`,
    /// SXTW) or zero-extends (`false`, UXTW) to 64 bits before scaling.
    pub extend: Option<bool>,
}

/// Standalone ROR and a rotated logical operand use the same masked count.
fn aarch64_rotate_immediate(func: &Function, inst: Inst) -> Option<(Value, u8)> {
    let InstData::Binary {
        op: op @ (BinaryOp::Rotl | BinaryOp::Rotr),
        args: [value, count],
    } = *func.inst_data(inst)
    else {
        return None;
    };
    let value = func.resolve(value);
    let mask = match func.value_type(value) {
        Type::I32 => 31,
        Type::I64 => 63,
        _ => return None,
    };
    let amount = crate::fold::iconst(func, count)? as u8;
    let right = if op == BinaryOp::Rotl {
        amount.wrapping_neg()
    } else {
        amount
    };
    Some((value, right & mask))
}

/// For 64-bit x86 addresses the masked shift must encode a scale of 1, 2, 4 or 8.
pub(crate) fn x86_scaled_index(func: &Function, shift: Inst) -> Option<(Value, u8)> {
    let InstData::Binary {
        op: BinaryOp::Shl,
        args: [index, amount],
    } = *func.inst_data(shift)
    else {
        return None;
    };
    let amount = (crate::fold::iconst(func, amount)? & 63) as u8;
    (amount <= 3).then(|| (func.resolve(index), amount))
}

/// Dense instruction indices, sparse operand lists. Fusion makes overrides
/// common enough that hashing every instruction in each liveness pass is costly.
#[derive(Default, Debug)]
struct OperandTable {
    indices: Vec<u32>,
    lists: Vec<Vec<Value>>,
}
impl OperandTable {
    fn get(&self, inst: &Inst) -> Option<&Vec<Value>> {
        let index = *self.indices.get(inst.index())?;
        if index == u32::MAX {
            None
        } else {
            Some(&self.lists[index as usize])
        }
    }
    fn insert(&mut self, inst: Inst, operands: Vec<Value>) {
        if self.indices.len() <= inst.index() {
            self.indices.resize(inst.index() + 1, u32::MAX);
        }
        let index = &mut self.indices[inst.index()];
        if *index == u32::MAX {
            *index = self.lists.len() as u32;
            self.lists.push(operands);
        } else {
            self.lists[*index as usize] = operands;
        }
    }
    fn remove(&mut self, inst: &Inst) {
        if let Some(index) = self.indices.get_mut(inst.index())
            && *index != u32::MAX
        {
            self.lists[*index as usize].clear();
            *index = u32::MAX;
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum MaskTestSource {
    Registers(Value, Value),
    EqualBytes { word: Value, addr: Value },
    Register(Value),
    Memory { addr: Value, ty: Type },
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum MemoryUpdate {
    Increment,
    Decrement,
    Immediate(Opcode, i32),
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct MemoryUpdateBranch {
    pub addr: Value,
    pub ty: Type,
    pub update: MemoryUpdate,
    pub compare: IntCC,
    pub borrow: bool,
}

/// One comparison of a chain, and whether OR rather than AND joins it to the
/// comparisons before it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ChainLink {
    pub compare: Inst,
    pub or: bool,
}

#[derive(Default, Debug)]
pub struct Selection {
    pub(crate) switch_bounds: HashMap<Inst, (u64, u64)>,
    constraints: HashMap<(Inst, ValuePart, OperandKind), Constraint>,
    /// Dense per-instruction "has any constraint" flags mirroring `constraints`.
    constrained: Vec<bool>,
    /// Target-proven GPRs untouched by a complete call lowering sequence.
    /// Absent entries retain the ordinary ABI clobber set.
    pub(crate) preserved_call_gprs: HashMap<Inst, u64>,
    /// Argument-bank registers that a register-only call writes before branching.
    pub(crate) call_argument_gprs: HashMap<Inst, u8>,
    pub matches: InstMatches,
    covered: Vec<bool>,
    /// The base and constant offset of each `ptradd` result that its memory
    /// accesses encode.
    pub(crate) addresses: HashMap<Value, (Value, i64)>,
    pub(crate) indexed_addresses: HashMap<Value, IndexedAddress>,
    /// An outer zero test uses the original integer compare, optionally inverted.
    pub(crate) conditions: HashMap<Inst, (Inst, bool)>,
    /// X86 exact-width adjacent ordinary load encoded as an integer CMP RHS.
    pub(crate) compare_memory: HashMap<Inst, Value>,
    pub(crate) compare_memory_immediate: HashMap<Inst, (Value, Type, i64)>,
    /// Literal-mask zero tests, consumed only for equality flags.
    pub(crate) mask_tests: HashMap<Inst, (MaskTestSource, i64)>,
    /// Size-only branches that consume flags directly from supported inline assembly.
    pub(crate) asm_memory_flag_branches: HashMap<Inst, u8>,
    pub(crate) memory_update_stores: HashMap<Inst, MemoryUpdate>,
    pub(crate) memory_update_branches: HashMap<Inst, MemoryUpdateBranch>,
    /// X86 adjacent load encoded as an integer binary RHS.
    pub(crate) binary_memory: HashMap<Inst, Value>,
    /// X86 adjacent quotient/multiply/subtract using the native remainder.
    pub(crate) division_remainders: HashMap<Inst, Inst>,
    /// AArch64 comparisons joined by AND and OR, in evaluation order.
    pub(crate) compare_chains: HashMap<Inst, Vec<ChainLink>>,
    /// Scalar compare consumed directly by a select.
    pub(crate) select_compares: HashMap<Inst, Inst>,
    /// Selects that read the flags of an earlier select's compare.
    pub(crate) select_flags: HashSet<Inst>,
    /// Address and type of the adjacent ordinary load that a sext consumes.
    pub(crate) extended_loads: HashMap<Inst, (Value, Type, bool)>,
    allocation_operands: OperandTable,
    // Operand occurrences removed by fold_operands, so later target folding
    // (including addresses known only after allocation) does not remove them twice.
    allocation_folds: HashMap<Inst, Vec<Value>>,
    /// Roots whose allocation operands are exactly the registers that their
    /// cover reads, indexed by instruction.
    exact_operands: Vec<bool>,
    /// Copy and scalar ABI register affinities, never constraints.
    pub hints: Hints,
    /// Keep heavily used values and coalesce spill homes on dense dispatch edges.
    pub(crate) large_dispatch_allocation: bool,
    /// Reduce spill traffic in x86 Bounded speed dispatch loops.
    pub(crate) dispatch_spill_optimizations: bool,
    /// Coalesce noninterfering spilled values across block edges on x86.
    pub(crate) group_spill_homes: bool,
    /// Repair repeated scalar spills within x86 Size's call-site allocation.
    pub(crate) compact_spill_repair: bool,
    /// Extra caller-saved registers available only to call-free spill segments.
    pub(crate) segment_gprs: u64,
    /// An atomic access of one register is one instruction, which writes
    /// only its result and lowering scratch registers.
    pub(crate) inline_atomics: bool,
    /// Scratch writes of sequences whose register effects are not audited.
    pub(crate) default_gpr_effect: u16,
    /// Registers that declared effects name beyond `default_gpr_effect`.
    pub(crate) fixed_gprs: u16,
    /// Registers that hold the exception and its selector when a landing pad
    /// starts. A target that leaves this empty lets no function with a
    /// personality repair its spills or save registers around calls.
    pub(crate) landing_pad_gprs: u16,
    gpr_effects: Vec<Option<u16>>,
    /// The cover that claimed each root instruction, indexed by instruction.
    owners: Vec<Option<Cover>>,
    /// Covers the selection options turned off. Empty by default, so a
    /// custom selector's plan runs every backend cover.
    disabled: CoverSet,
    /// Tree selection ran, so later covers may fuse across instructions.
    pub(crate) trees: bool,
    /// Results that get no location: a compare-and-swap's unused flag. The
    /// lowering computes a result only when it has a location.
    pub(crate) omitted_defs: HashSet<Value>,
    pub(crate) overflow_branches: HashMap<Inst, (Inst, bool)>,
}

/// Dense copy and scalar ABI preferences. The allocator may ignore a preference
/// when its register is occupied, outside the pool, or clobbered while live.
#[derive(Default, Debug)]
pub struct Hints {
    values: Vec<Option<Value>>,
    gprs: Vec<Option<GprPreference>>,
    alternative_gprs: HashMap<Value, Vec<GprPreference>>,
    rank_gprs: bool,
}

#[derive(Clone, Copy, Debug)]
struct GprPreference {
    register: u8,
    uses: u16,
}

impl Hints {
    pub fn insert(&mut self, result: Value, input: Value) {
        if self.values.len() <= result.index() {
            self.values.resize(result.index() + 1, None);
        }
        self.values[result.index()] = Some(input);
    }
    pub fn get(&self, result: Value) -> Option<Value> {
        self.values.get(result.index()).copied().flatten()
    }
    pub(crate) fn prefer_gpr(&mut self, value: Value, register: u8) {
        if self.gprs.len() <= value.index() {
            self.gprs.resize(value.index() + 1, None);
        }
        let preference = GprPreference { register, uses: 1 };
        let first = &mut self.gprs[value.index()];
        if let Some(first) = first {
            if self.rank_gprs {
                let preferred = if first.register == register {
                    first
                } else {
                    let others = self.alternative_gprs.entry(value).or_default();
                    if let Some(other) = others.iter_mut().find(|other| other.register == register)
                    {
                        other
                    } else {
                        others.push(preference);
                        return;
                    }
                };
                preferred.uses = preferred.uses.saturating_add(1);
            }
        } else {
            *first = Some(preference);
        }
    }

    pub(crate) fn forget_gpr(&mut self, value: Value) {
        if let Some(first) = self.gprs.get_mut(value.index()) {
            *first = None;
        }
    }

    pub(crate) fn rank_abi_gprs(&mut self) {
        self.rank_gprs = true;
    }

    pub(crate) fn gpr(&self, value: Value, available: impl Fn(u8) -> bool) -> Option<u8> {
        let first = self.gprs.get(value.index()).copied().flatten()?;
        let Some(others) = self.alternative_gprs.get(&value) else {
            return available(first.register).then_some(first.register);
        };
        // Each use counts one potential copy. Keep the first occurrence on ties.
        std::iter::once(first)
            .chain(others.iter().copied())
            .enumerate()
            .filter(|(_, preference)| available(preference.register))
            .max_by_key(|(index, preference)| (preference.uses, std::cmp::Reverse(*index)))
            .map(|(_, preference)| preference.register)
    }
    pub fn is_empty(&self) -> bool {
        self.values.is_empty() && self.gprs.is_empty()
    }
}

impl Selection {
    pub(crate) fn gpr_effect(&self, inst: Inst) -> u16 {
        self.declared_gpr_effect(inst)
            .unwrap_or(self.default_gpr_effect)
    }

    pub(crate) fn declared_gpr_effect(&self, inst: Inst) -> Option<u16> {
        self.gpr_effects.get(inst.index()).copied().flatten()
    }

    pub(crate) fn declare_gpr_effect(&mut self, inst: Inst, effect: u16) {
        if self.gpr_effects.len() <= inst.index() {
            self.gpr_effects.resize(inst.index() + 1, None);
        }
        self.gpr_effects[inst.index()] = Some(effect);
    }

    /// Every register that some instruction's effect can name.
    pub(crate) fn possible_gpr_effects(&self) -> u16 {
        self.default_gpr_effect | self.fixed_gprs | self.landing_pad_gprs
    }

    pub(crate) fn has_declared_gpr_effects(&self) -> bool {
        !self.gpr_effects.is_empty()
    }

    pub(crate) fn prefer_abi_gpr(
        &mut self,
        func: &Function,
        value: Value,
        loc: crate::regalloc::Loc,
    ) {
        let value = func.resolve(value);
        if matches!(
            func.value_type(value),
            Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::Ptr
        ) && let crate::regalloc::Loc::Reg(register) = loc
        {
            self.hints.prefer_gpr(value, register);
        }
    }

    /// Run after custom selection/constraints and before compare fusion. Keep
    /// the unmasked leaf live at the eventual compare/branch/select boundary.
    pub(crate) fn fold_mask_tests(
        &mut self,
        func: &Function,
        uses: &[u8],
        cover: Cover,
        branch_masks: bool,
        select_masks: bool,
        valid: impl Fn(Type, i64, bool) -> bool,
    ) {
        // Debug locations retain their existing materialized-value contract.
        if func.debug_loc.is_some()
            || !func.debug_vars.is_empty()
            || func.first_inst_loc().is_some()
        {
            return;
        }
        for block in func.blocks() {
            let insts = func.block_insts(block);
            for (end, &root) in insts.iter().enumerate() {
                let (masked, zero) = match *func.inst_data(root) {
                    InstData::Icmp {
                        cond: IntCC::Eq | IntCC::Ne,
                        args: [masked, zero],
                    } if crate::fold::iconst(func, zero) == Some(0)
                        && func.resolve(func.first_result(root)) == func.first_result(root) =>
                    {
                        (masked, Some(func.resolve(zero)))
                    }
                    InstData::Brif { cond, .. }
                        if branch_masks && !self.has_operand_override(root) =>
                    {
                        (cond, None)
                    }
                    InstData::Select { args }
                        if select_masks && !self.has_operand_override(root) =>
                    {
                        (args[0], None)
                    }
                    _ => continue,
                };
                let masked = func.resolve(masked);
                if !matches!(
                    func.value_type(masked),
                    Type::I8 | Type::I16 | Type::I32 | Type::I64
                ) || uses[masked.index()] != 1
                {
                    continue;
                }
                let ValueDef::Result(and, _) = func.value_def(masked) else {
                    continue;
                };
                let InstData::Binary {
                    op: BinaryOp::And,
                    args: inputs,
                } = *func.inst_data(and)
                else {
                    continue;
                };
                if func.inst_block(and) != block
                    || func.first_result(and) != masked
                    || [and, root]
                        .into_iter()
                        .any(|i| func.is_removed(i) || !self.is_free(i))
                {
                    continue;
                }
                let Some(start) = insts[..end].iter().rposition(|&i| i == and) else {
                    continue;
                };
                if !insts[start + 1..end].iter().all(|&i| {
                    matches!(func.inst_data(i), InstData::Iconst { .. }) && !self.has_constraint(i)
                }) {
                    continue;
                }
                for side in [1, 0] {
                    let Some(mask) = crate::fold::iconst(func, inputs[side]) else {
                        continue;
                    };
                    let mask = match func.value_type(masked) {
                        Type::I8 => i64::from(mask as u8),
                        Type::I16 => i64::from(mask as u16),
                        _ => mask,
                    };
                    let source = func.resolve(inputs[1 - side]);
                    // A prior selector may have encoded/elided a constant leaf.
                    if let ValueDef::Result(producer, _) = func.value_def(source)
                        && self.covered(producer)
                    {
                        continue;
                    }
                    if !valid(func.value_type(masked), mask, zero.is_none()) {
                        // A wide mask already available outside this block can
                        // feed TEST directly. Keep both inputs live at the branch.
                        let rhs = func.resolve(inputs[side]);
                        if cover == Cover::X86MaskTest
                            && matches!(func.inst_data(root), InstData::Brif { .. })
                            && func.value_type(masked) == Type::I64
                            && let ValueDef::Result(def, 0) = func.value_def(rhs)
                            && func.inst_block(def) != block
                            && !self.covered(def)
                            && self.is_free_with_raw_operands(func, and)
                        {
                            let mut operands = self.operands(func, root);
                            operands.splice(..1, [source, rhs]);
                            self.set_operands(root, operands);
                            self.claim(cover, root);
                            self.mask_tests
                                .insert(root, (MaskTestSource::Registers(source, rhs), mask));
                            self.cover(and);
                            break;
                        }
                        continue;
                    }
                    self.claim(cover, root);
                    let mut operand = MaskTestSource::Register(source);
                    if let Some(zero) = zero {
                        self.set_operands(root, vec![source]);
                        // The zero RHS is encoded by this recipe. Preserve
                        // the source leaf if it is the same value.
                        self.allocation_folds.insert(root, vec![zero]);
                    } else {
                        // The condition is the first operand.
                        let mut operands = self.operands(func, root);
                        if cover == Cover::X86MaskTest
                            && let ValueDef::Result(load, 0) = func.value_def(source)
                            && uses[source.index()] == 1
                            && self.is_free(load)
                            && !func.is_removed(load)
                            && let InstData::Load { addr, flags, ty } = *func.inst_data(load)
                            && !flags.volatile
                            && (ty == Type::I32 || i32::try_from(mask).is_ok())
                            && insts[..start].iter().rev().find(|&&i| {
                                !matches!(func.inst_data(i), InstData::Iconst { .. })
                                    || self.has_constraint(i)
                            }) == Some(&load)
                        {
                            // Move the exact access past only constants and
                            // the eliminated AND. Keep selected address leaves.
                            operands.splice(..1, self.operands(func, load));
                            self.cover(load);
                            operand = MaskTestSource::Memory { addr, ty };
                        } else {
                            operands[0] = source;
                        }
                        self.set_operands(root, operands);
                    }
                    self.mask_tests.insert(root, (operand, mask));
                    self.cover(and);
                    break;
                }
            }
        }
    }

    fn select_x86_indexed_address(
        &mut self,
        func: &Function,
        inst: Inst,
        addr: Value,
        ty: Type,
        uses: &[u8],
    ) -> bool {
        let addr = func.resolve(addr);
        let Some(1 | 2 | 4 | 8) = (if ty == Type::Ptr { Some(8) } else { ty.bytes() }) else {
            return false;
        };
        let single_use_def = |value: Value| {
            let ValueDef::Result(def, _) = func.value_def(value) else {
                return None;
            };
            (uses[value.index()] == 1
                && func.inst_block(def) == func.inst_block(inst)
                && !func.is_removed(def)
                && same_debug_line(func, def, inst))
            .then_some(def)
        };
        let Some(address) = single_use_def(addr) else {
            return false;
        };
        if self.covered(address) {
            return false;
        }
        let InstData::Binary {
            op: BinaryOp::Ptradd,
            args,
        } = *func.inst_data(address)
        else {
            return false;
        };
        let mut base = func.resolve(args[0]);
        let offset = func.resolve(args[1]);
        // Constants continue through the existing displacement selection path.
        if func.value_type(offset) != Type::I64 || crate::fold::iconst(func, offset).is_some() {
            return false;
        }
        // For p->items[i], the field offset precedes the variable index.
        let mut displacement = 0;
        if self.enabled(Cover::OffsetAddress)
            && let Some(field) = single_use_def(base)
            && self.is_free(field)
            && let InstData::Binary {
                op: BinaryOp::Ptradd,
                args: [ptr, field_offset],
            } = *func.inst_data(field)
            && let Some(disp) = crate::fold::iconst(func, field_offset)
            && let Ok(disp) = i32::try_from(disp)
        {
            base = func.resolve(ptr);
            displacement = disp;
            self.claim(Cover::OffsetAddress, field);
            self.cover(field);
        }
        let mut index = offset;
        let mut shift = 0;
        if let Some(producer) = single_use_def(offset)
            && !self.covered(producer)
            && let Some((arg, amount)) = x86_scaled_index(func, producer)
        {
            index = arg;
            shift = amount;
            self.cover(producer);
        }
        let mut operands = self.operands(func, inst);
        let position = operands.iter().position(|&v| v == addr).unwrap();
        operands.splice(position..=position, [base, index]);
        self.set_operands(inst, operands);
        self.indexed_addresses.insert(
            addr,
            IndexedAddress {
                base,
                index,
                shift,
                displacement,
                extend: None,
            },
        );
        self.claim(Cover::IndexedAddress, address);
        self.cover(address);
        true
    }

    /// Require a location at a selected sequence boundary. Parts must be
    /// resolved and present in the selected operands/results. Allocators must
    /// satisfy these requirements; emission rejects unsatisfied constraints.
    /// Fixed registers must belong to the target's allocatable pools.
    pub fn set_constraint(
        &mut self,
        inst: Inst,
        part: ValuePart,
        kind: OperandKind,
        constraint: Constraint,
    ) {
        self.constraints.insert((inst, part, kind), constraint);
        if self.constrained.len() <= inst.index() {
            self.constrained.resize(inst.index() + 1, false);
        }
        self.constrained[inst.index()] = true;
    }
    /// Whether any operand or result of `inst` carries a constraint.
    pub(crate) fn has_constraint(&self, inst: Inst) -> bool {
        self.constrained.get(inst.index()).copied().unwrap_or(false)
    }
    pub fn constraint(&self, inst: Inst, part: ValuePart, kind: OperandKind) -> Constraint {
        self.constraints
            .get(&(inst, part, kind))
            .copied()
            .unwrap_or(Constraint::Any)
    }
    pub(crate) fn constraints(&self) -> &HashMap<(Inst, ValuePart, OperandKind), Constraint> {
        &self.constraints
    }

    /// Fusion changes where operands are read. Publish the compare's selected
    /// leaves at the branch before allocation, rather than hiding this in emission.
    /// `uses` are `crate::fold::use_counts` of `func`.
    pub(crate) fn fuse_compares(
        &mut self,
        func: &Function,
        folds: impl Fn(&InstData) -> Vec<Value>,
        uses: &[u8],
        span: crate::fold::CompareSpan,
    ) -> HashSet<Value> {
        let is_chain = |inst| self.compare_chains.contains_key(&inst);
        let pairs = crate::fold::fused_compare_pairs(func, uses, span, is_chain, |compare| {
            // Delay only plain register comparisons. Selected memory operands
            // and wrapped conditions must keep their original read point.
            !self.compare_memory.contains_key(&compare)
                && !self.compare_memory_immediate.contains_key(&compare)
                && !self.conditions.contains_key(&compare)
                && !self.matches.contains_key(&compare)
        });
        self.fuse_compare_pairs(func, folds, pairs, Cover::CompareBranch)
    }

    /// Move single-use scalar compare inputs to the select's allocation boundary.
    /// Integer negation may separate the pair, as in an absolute-value select.
    pub(crate) fn fuse_x86_selects(
        &mut self,
        func: &Function,
        folds: impl Fn(&InstData) -> Vec<Value>,
        uses: &[u8],
        has_inline_asm: bool,
    ) {
        let candidate = |selection: &Self, insts: &[Inst], end: usize, args: [Value; 3], cond| {
            let select = insts[end];
            let mut compare = insts[end.checked_sub(1)?];
            if end >= 2
                && !has_inline_asm
                && matches!(
                    func.inst_data(compare),
                    InstData::Unary {
                        op: UnaryOp::Ineg,
                        ..
                    }
                )
                && matches!(
                    func.value_type(func.first_result(compare)),
                    Type::I32 | Type::I64
                )
                && selection.is_free(compare)
                && func.inst_loc(compare).map(|l| (l.file, l.line))
                    == func.inst_loc(select).map(|l| (l.file, l.line))
                && matches!(func.inst_data(insts[end - 2]), InstData::Icmp { .. })
                && !selection.matches.contains_key(&insts[end - 2])
                && func.inst_loc(insts[end - 2]).map(|l| (l.file, l.line))
                    == func.inst_loc(select).map(|l| (l.file, l.line))
            {
                // Re-emit the compare after NEG, which overwrites FLAGS.
                // Its SSA inputs remain live through the select via the
                // operand override installed by fuse_compare_at.
                compare = insts[end - 2];
            }
            let ty = func.value_type(func.resolve(args[1]));
            if matches!(ty, Type::F32 | Type::F64) {
                // A compare of the same type becomes the mask of the select.
                let ValueDef::Result(def, _) = func.value_def(cond) else {
                    return None;
                };
                let InstData::Fcmp { args, .. } = *func.inst_data(def) else {
                    return None;
                };
                return (uses[cond.index()] == 1
                    && !func.attrs.x86_no_sse
                    && func.value_type(func.resolve(args[0])) == ty)
                    .then(|| selection.delayed_compare(func, insts, end, cond, Target::X86))
                    .flatten();
            }
            if !matches!(ty, Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::Ptr) {
                return None;
            }
            let scalar = match *func.inst_data(compare) {
                InstData::Icmp { args, .. } => func.value_type(func.resolve(args[0])) != Type::I128,
                InstData::Fcmp { .. } => true,
                _ => false,
            };
            if func.inst_results(compare).first() != Some(&cond) {
                return (!has_inline_asm)
                    .then(|| selection.delayed_compare(func, insts, end, cond, Target::X86))
                    .flatten();
            }
            // A memory compare keeps its position and its Boolean result.
            if !scalar
                || matches!(
                    selection.owner(compare),
                    Some(Cover::X86CompareMemory | Cover::ZeroTest)
                )
            {
                return None;
            }
            if let Some(a) = func.inst_loc(compare)
                && func
                    .inst_loc(select)
                    .is_none_or(|b| a.file != b.file || a.line != b.line)
            {
                return None;
            }
            Some(compare)
        };
        // Other selects branch around a move.
        let reads_flags = |ty: Type| ty.is_int() && ty != Type::I128 || ty == Type::Ptr;
        self.fuse_selects(
            func,
            folds,
            uses,
            Cover::X86SelectCompare,
            candidate,
            reads_flags,
        );
    }

    /// Delay an integer compare to its sole select consumer. Only cross a
    /// bounded window of small, pure integer definitions: never effects, traps,
    /// other condition producers, or an explicit allocation/debug boundary.
    pub(crate) fn fuse_aarch64_selects(
        &mut self,
        func: &Function,
        folds: impl Fn(&InstData) -> Vec<Value>,
        uses: &[u8],
    ) {
        let reads_flags = |ty: Type| {
            ty.is_int() && ty != Type::I128 || matches!(ty, Type::Ptr | Type::F32 | Type::F64)
        };
        let candidate = |selection: &Self, insts: &[Inst], end: usize, args: [Value; 3], cond| {
            reads_flags(func.value_type(func.resolve(args[1])))
                .then(|| selection.delayed_compare(func, insts, end, cond, Target::Aarch64))
                .flatten()
        };
        self.fuse_selects(
            func,
            folds,
            uses,
            Cover::Aarch64SelectCompare,
            candidate,
            reads_flags,
        );
    }

    /// The compare that defines `cond`, when only small pure definitions stand
    /// between it and the select at `end`.
    fn delayed_compare(
        &self,
        func: &Function,
        insts: &[Inst],
        end: usize,
        cond: Value,
        target: Target,
    ) -> Option<Inst> {
        let select = insts[end];
        let ValueDef::Result(compare, _) = func.value_def(cond) else {
            return None;
        };
        let arm = target == Target::Aarch64;
        let chain = self.compare_chains.contains_key(&compare);
        match *func.inst_data(compare) {
            _ if chain => {}
            InstData::Icmp { args, .. } | InstData::Fcmp { args, .. } => {
                match func.value_type(func.resolve(args[0])) {
                    Type::I32 | Type::I64 | Type::Ptr | Type::F32 | Type::F64 => {}
                    Type::I8 | Type::I16 if arm => {}
                    _ => return None,
                }
            }
            _ => return None,
        }
        let begin = end.saturating_sub(if arm { 12 } else { 5 });
        let start = begin + insts[begin..end].iter().position(|&i| i == compare)?;
        let location = func.inst_loc(select).map(|l| (l.file, l.line));
        if insts[start..=end].iter().any(|&i| {
            func.is_removed(i)
                // An immediate-only constant may already be covered
                // by operand folding (e.g. the 17 in balance's SUB).
                // It has no emission or allocation boundary to move.
                || (self.covered(i)
                    && (i == compare
                        || i == select
                        || !matches!(func.inst_data(i), InstData::Iconst { .. })))
                || (i == compare && !chain && self.owner(i).is_some())
                || self.matches.contains_key(&i)
                || self.conditions.contains_key(&i)
                || self.has_constraint(i)
                || func.inst_loc(i).map(|l| (l.file, l.line)) != location
        }) {
            return None;
        }
        insts[start + 1..end]
            .iter()
            .all(|&i| {
                let small = func.inst_results(i).len() == 1
                    && match func.value_type(func.first_result(i)) {
                        Type::I32 | Type::I64 => true,
                        Type::I8 | Type::I16 | Type::Ptr => arm,
                        _ => false,
                    };
                small
                    && (matches!(
                        func.inst_data(i),
                        InstData::Iconst { .. }
                            | InstData::Binary {
                                op: BinaryOp::Iadd
                                    | BinaryOp::Isub
                                    | BinaryOp::Imul
                                    | BinaryOp::And
                                    | BinaryOp::Or
                                    | BinaryOp::Xor
                                    | BinaryOp::Shl
                                    | BinaryOp::Ushr
                                    | BinaryOp::Sshr,
                                ..
                            }
                    ) || arm
                        && matches!(
                            func.inst_data(i),
                            InstData::Binary {
                                op: BinaryOp::Ptradd,
                                ..
                            } | InstData::Convert { .. }
                                | InstData::StackAddr { .. }
                                | InstData::Load { .. }
                                | InstData::Icmp { .. }
                                | InstData::Select { .. }
                        ))
            })
            .then_some(compare)
    }

    fn fuse_selects(
        &mut self,
        func: &Function,
        folds: impl Fn(&InstData) -> Vec<Value>,
        uses: &[u8],
        cover: Cover,
        candidate: impl Fn(&Self, &[Inst], usize, [Value; 3], Value) -> Option<Inst>,
        reads_flags: impl Fn(Type) -> bool,
    ) {
        let mut pairs = Vec::new();
        for block in func.blocks() {
            let insts = func.block_insts(block);
            for (index, &select) in insts.iter().enumerate() {
                let InstData::Select { args } = *func.inst_data(select) else {
                    continue;
                };
                let cond = func.resolve(args[0]);
                let count = uses[cond.index()];
                if !(1..crate::fold::MAX_USES).contains(&count) {
                    continue;
                }
                let others = if count == 1 {
                    Vec::new()
                } else {
                    self.flag_readers(func, &insts[index + 1..], cond, uses, &reads_flags)
                };
                if others.len() + 1 == usize::from(count)
                    && let Some(compare) = candidate(self, insts, index, args, cond)
                    && func.inst_results(compare).first() == Some(&cond)
                {
                    pairs.push((cond, compare, select, others));
                }
            }
        }
        for (cond, compare, select, others) in pairs {
            if !self.fuse_compare_at(func, &folds, cond, compare, select, cover) {
                continue;
            }
            self.select_compares.insert(select, compare);
            for other in others {
                let mut args = self.operands(func, other);
                args.retain(|&v| v != cond);
                self.claim(cover, other);
                self.set_remaining_operands(other, args);
                self.select_flags.insert(other);
            }
        }
    }

    /// The selects on `cond` that follow with only plain memory accesses in
    /// between, which preserve the flags on both targets.
    fn flag_readers(
        &self,
        func: &Function,
        insts: &[Inst],
        cond: Value,
        uses: &[u8],
        reads_flags: impl Fn(Type) -> bool,
    ) -> Vec<Inst> {
        let mut readers = Vec::new();
        for &inst in insts {
            match *func.inst_data(inst) {
                _ if !self.is_free(inst) => break,
                InstData::Select { args }
                    if func.resolve(args[0]) == cond
                        && reads_flags(func.value_type(func.resolve(args[1])))
                        && uses[func.first_result(inst).index()] != 0 =>
                {
                    readers.push(inst);
                }
                InstData::Load { ty, .. } if reads_flags(ty) => {}
                InstData::Store { value, .. }
                    if reads_flags(func.value_type(func.resolve(value))) => {}
                _ => break,
            }
        }
        readers
    }

    fn fuse_compare_pairs(
        &mut self,
        func: &Function,
        folds: impl Fn(&InstData) -> Vec<Value>,
        pairs: Vec<(Value, Inst, Inst)>,
        cover: Cover,
    ) -> HashSet<Value> {
        pairs
            .into_iter()
            .filter_map(|(cond, compare, branch)| {
                self.fuse_compare_at(func, &folds, cond, compare, branch, cover)
                    .then_some(cond)
            })
            .collect()
    }

    fn fuse_compare_at(
        &mut self,
        func: &Function,
        folds: &impl Fn(&InstData) -> Vec<Value>,
        cond: Value,
        compare: Inst,
        consumer: Inst,
        cover: Cover,
    ) -> bool {
        let mut args = self.operands(func, consumer);
        let Some(i) = args.iter().position(|&v| v == cond) else {
            return false;
        };
        if self.covered(compare)
            || self.covered(consumer)
            || self.has_constraint(compare)
            || self.has_constraint(consumer)
        {
            return false;
        }
        args.remove(i);
        args.extend(self.compare_leaves(func, folds, compare));
        self.claim(cover, consumer);
        self.set_remaining_operands(consumer, args);
        self.cover(compare);
        true
    }

    /// The registers that `compare` reads once its immediates are encoded.
    fn compare_leaves(
        &self,
        func: &Function,
        folds: &impl Fn(&InstData) -> Vec<Value>,
        compare: Inst,
    ) -> Vec<Value> {
        let mut leaves = self.operands(func, compare);
        let mut folded = folds(self.folded_data(func, compare));
        self.remaining_folds(func, compare, &mut folded);
        for value in folded {
            if let Some(i) = leaves.iter().position(|&v| v == value) {
                leaves.remove(i);
            }
        }
        leaves
    }

    /// Compares of one register with an immediate that only branches read:
    /// each branch reads the register in place of the flag, so as many values
    /// stay live and no instruction makes the flag. Runs after the adjacent
    /// pairs of [`Self::fuse_compares`] and returns the flags.
    ///
    /// A branch that tests the register in one instruction may be anywhere, and
    /// there may be several: `cbz` and `cbnz` test a whole register for zero,
    /// `tbz` and `tbnz` a sign. Other compares must be in the block of their
    /// only branch, which may be in a loop that the flag is computed before.
    pub(crate) fn fuse_distant_compares(
        &mut self,
        func: &Function,
        folds: impl Fn(&InstData) -> Vec<Value>,
        uses: &[u8],
    ) -> HashSet<Value> {
        struct Flag {
            value: Value,
            compare: Inst,
            branches: Vec<Inst>,
            uses: usize,
        }
        let mut fused = HashSet::default();
        // Debug locations keep the instruction that a line stops at.
        if func.first_inst_loc().is_some() {
            return fused;
        }
        let saturated = usize::from(crate::fold::MAX_USES);
        let mut flags: Vec<Flag> = Vec::new();
        let mut shared: HashMap<Value, usize> = HashMap::default();
        let mut recount = false;
        for block in func.blocks() {
            let Some(&branch) = func.block_insts(block).last() else {
                continue;
            };
            let InstData::Brif { cond, .. } = *func.inst_data(branch) else {
                continue;
            };
            let value = func.resolve(cond);
            let ValueDef::Result(compare, 0) = func.value_def(value) else {
                continue;
            };
            let InstData::Icmp { cond, args } = *func.inst_data(compare) else {
                continue;
            };
            let ty = func.value_type(func.resolve(args[0]));
            let one_instruction = crate::fold::iconst(func, args[1]) == Some(0)
                && match cond {
                    IntCC::Eq | IntCC::Ne => matches!(ty, Type::I32 | Type::I64 | Type::Ptr),
                    IntCC::Slt | IntCC::Sge => self.trees && !func.attrs.optnone,
                    _ => false,
                };
            let uses = usize::from(uses[value.index()]);
            let local = uses == 1 && func.inst_block(compare) == block;
            let available = self.is_free(compare)
                || local
                    && self.owner(compare) == Some(Cover::Aarch64MaskTest)
                    && !self.covered(compare)
                    && !self.has_constraint(compare);
            if !available
                || !self.is_free(branch)
                || ty == Type::I128
                || !(local || one_instruction)
            {
                continue;
            }
            if uses > 1 {
                if let Some(&known) = shared.get(&value) {
                    flags[known].branches.push(branch);
                    continue;
                }
                shared.insert(value, flags.len());
                recount |= uses == saturated;
            }
            flags.push(Flag {
                value,
                compare,
                branches: vec![branch],
                uses: if uses == saturated { 0 } else { uses },
            });
        }
        if recount {
            for (_, inst) in func.layout_insts() {
                func.inst_data(inst).for_each_operand(|v| {
                    let v = func.resolve(v);
                    if usize::from(uses[v.index()]) == saturated
                        && let Some(&known) = shared.get(&v)
                    {
                        flags[known].uses += 1;
                    }
                });
            }
        }
        for flag in flags {
            let leaves = self.compare_leaves(func, &folds, flag.compare);
            let [source] = leaves[..] else {
                continue;
            };
            if flag.uses != flag.branches.len() {
                continue;
            }
            for branch in flag.branches {
                let mut args = self.operands(func, branch);
                args.retain(|&v| v != flag.value);
                args.push(source);
                self.claim(Cover::CompareBranch, branch);
                self.set_remaining_operands(branch, args);
            }
            self.cover(flag.compare);
            fused.insert(flag.value);
        }
        fused
    }

    /// A compare-and-swap's flag whose only use is the `brif` right after
    /// it: the branch tests the flags the compare-and-swap leaves, eq when
    /// it stored, and the flag gets no register. Allocator moves between the
    /// two keep the flags, as for a fused compare. With `wide_compares` the
    /// same holds for an `i128` compare, which keeps its position because
    /// its lowering needs the argument registers. `uses` are
    /// `crate::fold::use_counts` of `func`.
    pub(crate) fn fuse_flag_branches(
        &mut self,
        func: &Function,
        uses: &[u8],
        wide_compares: bool,
    ) -> HashSet<Value> {
        let mut fused = HashSet::default();
        for block in func.blocks() {
            // A branch ends its block.
            let &[.., producer, branch] = func.block_insts(block) else {
                continue;
            };
            let &InstData::Brif { cond, .. } = func.inst_data(branch) else {
                continue;
            };
            let flag = match *func.inst_data(producer) {
                InstData::AtomicCas { .. } => func.inst_results(producer)[1],
                InstData::Icmp { args, .. }
                    if wide_compares && func.value_type(func.resolve(args[0])) == Type::I128 =>
                {
                    func.first_result(producer)
                }
                _ => continue,
            };
            if func.resolve(cond) != flag
                || uses[flag.index()] != 1
                || self.covered(producer)
                || self.covered(branch)
                || self.has_constraint(branch)
            {
                continue;
            }
            let mut args = self.operands(func, branch);
            let Some(i) = args.iter().position(|&v| v == flag) else {
                continue;
            };
            args.remove(i);
            self.claim(Cover::CompareBranch, branch);
            self.set_remaining_operands(branch, args);
            self.omitted_defs.insert(flag);
            fused.insert(flag);
        }
        fused
    }

    /// Choose only measured same-block scalar multiply alternatives.
    pub(crate) fn tune_multiplications(&mut self, func: &Function, cpu: crate::tuning::TuningCpu) {
        for (_, inst) in func.layout_insts() {
            // Preserve existing larger covers, including multiply-add fusion.
            if self.covered(inst) || self.matches.contains_key(&inst) {
                continue;
            }
            let InstData::Binary {
                op: BinaryOp::Imul,
                args,
            } = *func.inst_data(inst)
            else {
                continue;
            };
            let ty = func.value_type(func.resolve(args[0]));
            let bits = match ty {
                Type::I32 => 32,
                Type::I64 => 64,
                _ => continue,
            };
            for side in [1, 0] {
                let Some(constant) = crate::fold::iconst(func, args[side]) else {
                    continue;
                };
                let Some(shift) = cpu.multiply_shift(bits, constant) else {
                    continue;
                };
                let value = func.resolve(args[1 - side]);
                self.claim(Cover::Aarch64MultiplyShift, inst);
                self.matches.insert(
                    inst,
                    Match {
                        machine: Machine::ShiftAdd,
                        args: vec![value, value],
                        shift,
                    },
                );
                self.allocation_operands.remove(&inst);
                break;
            }
        }
    }

    /// Suppress an instruction subsumed by a selected root. Custom selectors
    /// must preserve all side effects and every use of its results.
    pub fn cover(&mut self, inst: Inst) {
        if self.covered.len() <= inst.index() {
            self.covered.resize(inst.index() + 1, false);
        }
        self.covered[inst.index()] = true;
    }
    /// Override allocation operands after encoding values in a target operand.
    /// Values must be resolved and include every value read by the emitter.
    pub fn set_operands(&mut self, inst: Inst, operands: Vec<Value>) {
        self.allocation_operands.insert(inst, operands);
        self.allocation_folds.remove(&inst);
    }

    /// Changes the operands that `inst` has left after
    /// [`Self::fold_operands`], when a cover adds registers to them or takes
    /// some away. The folds already applied stay on record. Each took its
    /// operand out of the list, so a later scan must not apply it again to
    /// another operand that reads the same value.
    pub(crate) fn set_remaining_operands(&mut self, inst: Inst, operands: Vec<Value>) {
        self.allocation_operands.insert(inst, operands);
    }

    /// Override allocation operands with the registers that a cover reads
    /// in place of the instruction's own lowering. No fold of that lowering
    /// applies to them, even one of a value that the cover reads.
    pub(crate) fn set_exact_operands(&mut self, inst: Inst, operands: Vec<Value>) {
        self.set_operands(inst, operands);
        if self.exact_operands.len() <= inst.index() {
            self.exact_operands.resize(inst.index() + 1, false);
        }
        self.exact_operands[inst.index()] = true;
    }

    pub(crate) fn clear_operand_override(&mut self, inst: Inst) {
        self.allocation_operands.remove(&inst);
    }

    pub(crate) fn remaining_folds(&self, func: &Function, inst: Inst, folds: &mut Vec<Value>) {
        if self.exact_operands.get(inst.index()) == Some(&true) {
            folds.clear();
            return;
        }
        for value in folds.iter_mut() {
            *value = func.resolve(*value);
        }
        if let Some(previous) = self.allocation_folds.get(&inst) {
            for &value in previous {
                if let Some(i) = folds.iter().position(|&v| v == value) {
                    folds.swap_remove(i);
                }
            }
        }
    }

    pub(crate) fn folded_data<'a>(&self, func: &'a Function, inst: Inst) -> &'a InstData {
        let source = self
            .conditions
            .get(&inst)
            .map_or(inst, |&(source, _)| source);
        func.inst_data(source)
    }

    pub fn covered(&self, inst: Inst) -> bool {
        self.covered.get(inst.index()).copied().unwrap_or(false)
    }
    /// Record that `cover` owns `root`: the backend lowers `root` through
    /// that cover. Each root has at most one owner. The cover itself covers
    /// the instructions it consumes and publishes the root's operands.
    pub(crate) fn claim(&mut self, cover: Cover, root: Inst) {
        if self.owners.len() <= root.index() {
            self.owners.resize(root.index() + 1, None);
        }
        let owner = &mut self.owners[root.index()];
        debug_assert!(owner.is_none(), "{root} claimed by {owner:?} and {cover:?}");
        *owner = Some(cover);
    }
    /// Whether the selection options allow `cover` to run.
    pub fn enabled(&self, cover: Cover) -> bool {
        !self.disabled.contains(cover)
    }
    /// The cover that claimed `inst` as its root, if any.
    pub fn owner(&self, inst: Inst) -> Option<Cover> {
        self.owners.get(inst.index()).copied().flatten()
    }
    /// Every claimed root and its cover, in instruction order.
    pub fn claims(&self) -> impl Iterator<Item = (Inst, Cover)> + '_ {
        self.owners
            .iter()
            .enumerate()
            .filter_map(|(i, owner)| owner.map(|cover| (Inst::new(i), cover)))
    }
    /// Whether a cover may consume `inst` or claim it as a root: no cover,
    /// tree match or constraint has a claim on it, and nothing covered it.
    pub(crate) fn is_free(&self, inst: Inst) -> bool {
        !self.covered(inst)
            && self.owner(inst).is_none()
            && !self.matches.contains_key(&inst)
            && !self.has_constraint(inst)
    }
    /// A free instruction whose allocation still sees its original operands.
    pub(crate) fn is_free_with_raw_operands(&self, func: &Function, inst: Inst) -> bool {
        self.is_free(inst) && {
            let mut raw = Vec::new();
            func.inst_data(inst)
                .for_each_operand(|v| raw.push(func.resolve(v)));
            self.operands(func, inst) == raw
        }
    }
    pub(crate) fn has_operand_override(&self, inst: Inst) -> bool {
        self.allocation_operands.get(&inst).is_some()
    }
    pub fn operands(&self, func: &Function, inst: Inst) -> Vec<Value> {
        if self.covered(inst) || func.inst_data(inst).is_lifetime_marker() {
            return vec![];
        }
        if let Some(args) = self.allocation_operands.get(&inst) {
            return args.clone();
        }
        if let Some(m) = self.matches.get(&inst) {
            return m.args.clone();
        }
        let mut args = vec![];
        func.inst_data(inst)
            .for_each_operand(|v| args.push(func.resolve(v)));
        args
    }
    pub fn for_each_operand(&self, func: &Function, inst: Inst, mut f: impl FnMut(Value)) {
        if self.covered(inst) || func.inst_data(inst).is_lifetime_marker() {
            return;
        }
        if let Some(args) = self.allocation_operands.get(&inst) {
            args.iter().copied().for_each(f);
        } else if let Some(m) = self.matches.get(&inst) {
            m.args.iter().copied().for_each(f);
        } else {
            func.inst_data(inst)
                .for_each_operand(|v| f(func.resolve(v)));
        }
    }
    /// Remove operands encoded as immediates/addresses from the allocation
    /// graph. A value used elsewhere remains materialized for those uses.
    ///
    /// `folds` names only `stack_addr`, `iconst` and null pointer results, as for
    /// `crate::fold::folded_values`, which also gives each instruction's.
    pub fn fold_operands(&mut self, func: &Function, folds: impl Fn(&InstData) -> Vec<Value>) {
        let mut record = crate::fold::FoldRecord::default();
        let elided = crate::fold::folded_values_recording(
            func,
            self,
            |data, out| out.extend(folds(data)),
            &mut record,
        );
        // Elided results are defined by instructions without register operands.
        for (_, inst) in func.layout_insts() {
            if func
                .inst_results(inst)
                .first()
                .is_some_and(|v| elided.contains(v))
            {
                self.cover(inst);
            }
        }
        for &(inst, start, end) in &record.insts {
            let mut folded = record.values[start as usize..end as usize].to_vec();
            let mut args = self.operands(func, inst);
            folded.retain(|value| {
                if let Some(i) = args.iter().position(|v| v == value) {
                    args.remove(i);
                    true
                } else {
                    false
                }
            });
            if folded.is_empty() {
                continue;
            }
            self.allocation_folds
                .entry(inst)
                .or_default()
                .extend(folded);
            self.allocation_operands.insert(inst, args);
        }
    }
    #[cfg(test)]
    pub fn compute(func: &Function, target: Target) -> Self {
        Self::compute_with_options(func, target, crate::SelectionOptions::ALL)
    }
    pub fn compute_with_options(
        func: &Function,
        target: Target,
        options: crate::SelectionOptions,
    ) -> Self {
        Self::compute_with_uses(func, target, options, None)
    }
    /// [`Self::compute_with_options`], with the raw IR use counts of
    /// `crate::fold::use_counts` if the caller has them.
    pub fn compute_with_uses(
        func: &Function,
        target: Target,
        options: crate::SelectionOptions,
        counted: Option<&[u8]>,
    ) -> Self {
        let mut plan = Self {
            disabled: CoverSet::ALL.difference(options.covers),
            trees: options.trees,
            ..Self::default()
        };
        if !options.trees && !options.register_hints {
            return plan;
        }
        // Tree legality only distinguishes exactly one use from zero/many.
        // Hint-only selection does not need any whole-function use counts.
        let uses = match counted {
            _ if !options.trees => std::borrow::Cow::Owned(Vec::new()),
            Some(uses) => std::borrow::Cow::Borrowed(uses),
            None => std::borrow::Cow::Owned(crate::fold::use_counts(func)),
        };
        if options.trees && target == Target::Aarch64 {
            crate::aarch64::address_offsets::select(func, &mut plan);
            crate::aarch64::indexed_address::select(func, &mut plan);
        }
        let facts = crate::value_bits::ValueBits::new(func);
        let opaque_flags = std::cell::OnceCell::new();
        let observes_flags = || {
            *opaque_flags.get_or_init(|| {
                func.layout_insts().any(|(_, i)| {
                    matches!(
                        func.inst_data(i),
                        InstData::InlineAsm { .. }
                            | InstData::X86RflagsRegion { .. }
                            | InstData::Intrinsic {
                                id: keel_ir::Intrinsic::X86RflagsRead
                                    | keel_ir::Intrinsic::X86RflagsSwap,
                                ..
                            }
                    )
                })
            })
        };
        // Reverse block/instruction order gives larger consumers first choice
        // without allocating another entry for every instruction. Block ownership
        // is already stored in Function; no Inst-to-Block hash table is needed.
        let blocks: Vec<_> = if options.trees {
            func.blocks().collect()
        } else {
            Vec::new()
        };
        for &block in blocks.iter().rev() {
            for (end, &inst) in func.block_insts(block).iter().enumerate().rev() {
                if plan.covered(inst) {
                    continue;
                }
                if plan.enabled(Cover::BoundedSwitch)
                    && let InstData::Switch { arg, cases, .. } = func.inst_data(inst)
                    && let Some(bytes) = func.value_type(func.resolve(*arg)).bytes()
                    && bytes <= 8
                {
                    let mask = u64::MAX >> (64 - 8 * bytes);
                    let mut switch = crate::lowering::SwitchPlan::new(cases, mask);
                    // Reject sparse cases before requesting any value analysis.
                    if switch.jump_table()
                        && let Some(bounds) = facts.unsigned_bounds(*arg)
                        && switch.bound(bounds, target == Target::X86)
                        && !observes_flags()
                    {
                        plan.claim(Cover::BoundedSwitch, inst);
                        plan.switch_bounds.insert(inst, bounds);
                    }
                    continue;
                }
                if target == Target::Aarch64
                    && plan.enabled(Cover::Aarch64RotateImmediate)
                    && let Some((value, amount)) = aarch64_rotate_immediate(func, inst)
                {
                    plan.claim(Cover::Aarch64RotateImmediate, inst);
                    plan.matches.insert(
                        inst,
                        Match {
                            machine: Machine::RorImmediate { amount },
                            args: vec![value],
                            shift: 0,
                        },
                    );
                    continue;
                }
                // Preserve the quotient and its trap guard at the original
                // instruction. With exactly this adjacent sequence, emission
                // between IDIV/DIV and the remainder read only moves registers
                // or spill homes; no operation can clobber reserved RDX.
                if target == Target::X86 && end >= 2 && plan.enabled(Cover::X86DivisionRemainder) {
                    let insts = func.block_insts(block);
                    let (division, product) = (insts[end - 2], insts[end - 1]);
                    if let InstData::Binary {
                        op: BinaryOp::Isub,
                        args: sub,
                    } = *func.inst_data(inst)
                        && let InstData::Binary {
                            op: BinaryOp::Imul,
                            args: mul,
                        } = *func.inst_data(product)
                        && let InstData::Binary {
                            op: BinaryOp::Sdiv | BinaryOp::Udiv,
                            args: div,
                        } = *func.inst_data(division)
                        && matches!(
                            func.value_type(func.resolve(div[0])),
                            Type::I8 | Type::I16 | Type::I32 | Type::I64
                        )
                        && crate::integer_division::reducible_divisor(
                            func,
                            func.inst_data(division),
                        )
                        .is_none()
                        && let quotient = func.resolve(func.first_result(division))
                        && quotient == func.first_result(division)
                        && func.resolve(sub[0]) == func.resolve(div[0])
                        && func.resolve(sub[1]) == func.first_result(product)
                        && uses[func.first_result(product).index()] == 1
                        && ((func.resolve(mul[0]) == quotient
                            && func.resolve(mul[1]) == func.resolve(div[1]))
                            || (func.resolve(mul[1]) == quotient
                                && func.resolve(mul[0]) == func.resolve(div[1])))
                        && !plan.covered(product)
                        && !plan.covered(division)
                        && [division, product]
                            .into_iter()
                            .all(|i| same_debug_line(func, i, inst))
                    {
                        plan.claim(Cover::X86DivisionRemainder, inst);
                        plan.cover(product);
                        plan.set_operands(inst, vec![quotient]);
                        plan.division_remainders.insert(inst, division);
                        continue;
                    }
                }
                // A compare produces exactly 0 or 1. Its unsigned extension
                // and an equality test against zero can use the original
                // condition. Keep this cover contiguous (constants aside).
                if let InstData::Icmp {
                    cond: cc @ (IntCC::Eq | IntCC::Ne),
                    args,
                } = *func.inst_data(inst)
                    && plan.enabled(Cover::ZeroTest)
                    && crate::fold::iconst(func, args[1]) == Some(0)
                    && let ValueDef::Result(convert, _) = func.value_def(func.resolve(args[0]))
                    && let InstData::Convert {
                        op: ConvertOp::Uext,
                        ty,
                        arg,
                    } = *func.inst_data(convert)
                    && matches!(ty, Type::I16 | Type::I32 | Type::I64)
                    && let ValueDef::Result(compare, _) = func.value_def(func.resolve(arg))
                    && let InstData::Icmp { args: inputs, .. } = *func.inst_data(compare)
                    && func.value_type(func.resolve(inputs[0])) != Type::I128
                    && uses[func.resolve(arg).index()] == 1
                    && uses[func.resolve(args[0]).index()] == 1
                    && func.inst_block(compare) == block
                    && func.inst_block(convert) == block
                    && !plan.covered(compare)
                    && !plan.covered(convert)
                    && !func.is_removed(compare)
                    && !func.is_removed(convert)
                {
                    let insts = func.block_insts(block);
                    let start = insts[..end].iter().rposition(|&i| i == compare).unwrap();
                    let local = insts[start..=end].iter().all(|&i| {
                        (i == compare
                            || i == convert
                            || i == inst
                            || matches!(func.inst_data(i), InstData::Iconst { .. }))
                            && same_debug_line(func, i, inst)
                    });
                    if local {
                        plan.claim(Cover::ZeroTest, inst);
                        plan.conditions.insert(inst, (compare, cc == IntCC::Eq));
                        plan.set_operands(inst, plan.operands(func, compare));
                        plan.cover(compare);
                        plan.cover(convert);
                    }
                    continue;
                }
                // Keep the effect at its original instruction. Only the pure address
                // calculation is consumed; atomic operations are deliberately excluded.
                let memory = match *func.inst_data(inst) {
                    InstData::Load { ty, addr, .. } => Some((addr, ty)),
                    InstData::Store { value, addr, .. } => {
                        Some((addr, func.value_type(func.resolve(value))))
                    }
                    _ => None,
                };
                if let Some((addr, ty)) = memory {
                    if target == Target::X86
                        && plan.enabled(Cover::IndexedAddress)
                        && plan.select_x86_indexed_address(func, inst, addr, ty, &uses)
                    {
                        continue;
                    }
                    let addr = func.resolve(addr);
                    if plan.enabled(Cover::OffsetAddress)
                        && uses[addr.index()] == 1
                        && let ValueDef::Result(child, _) = func.value_def(addr)
                        && func.inst_block(child) == block
                        && !plan.covered(child)
                        && !func.is_removed(child)
                        && let InstData::Binary {
                            op: BinaryOp::Ptradd,
                            args,
                        } = *func.inst_data(child)
                        && func.value_type(func.resolve(args[1])) == Type::I64
                        && let Some(offset) = crate::fold::iconst(func, args[1])
                        && let Some(size) = (if ty == Type::Ptr { Some(8) } else { ty.bytes() })
                            .filter(|&size| {
                                size <= 8
                                    || target == Target::Aarch64 && ty.is_vector() && size == 16
                                    // Bounded x86 pilot: this ordinary load emits one
                                    // exact m128 MOVDQU, or feeds the closed AVX2
                                    // m128 widening cover. Do not admit i128 (split
                                    // accesses), stores, volatile or other vectors.
                                    || target == Target::X86
                                        && matches!(
                                            func.inst_data(inst),
                                            InstData::Load {
                                                ty: Type::Vector(keel_ir::VectorType::I32x4),
                                                flags,
                                                ..
                                            } if !flags.volatile
                                        )
                                        && !plan.has_constraint(inst)
                                        && !plan.has_constraint(child)
                            })
                        && match target {
                            // A scaled unsigned or an unscaled signed offset.
                            Target::Aarch64 => {
                                (-256..256).contains(&offset)
                                    || offset >= 0
                                        && offset % i64::from(size) == 0
                                        && offset / i64::from(size) < 4096
                            }
                            Target::X86 => i32::try_from(offset).is_ok(),
                        }
                        && same_debug_line(func, child, inst)
                    {
                        let base = func.resolve(args[0]);
                        let mut operands = plan.operands(func, inst);
                        let index = operands.iter().position(|&v| v == addr).unwrap();
                        operands[index] = base;
                        plan.set_operands(inst, operands);
                        plan.addresses.insert(addr, (base, offset));
                        plan.claim(Cover::OffsetAddress, child);
                        plan.cover(child);
                    }
                    continue;
                }
                let InstData::Binary { op, args } = *func.inst_data(inst) else {
                    continue;
                };
                let ty = func.value_type(func.resolve(args[0]));
                if !matches!(ty, Type::I32 | Type::I64 | Type::Ptr) {
                    continue;
                }
                if target == Target::X86
                    && op == BinaryOp::Shl
                    && plan.enabled(Cover::X86ScaledShiftCount)
                    && crate::fold::iconst(func, args[1]) == Some(1)
                    && let Some(&next) = func.block_insts(block).get(end + 1)
                    && let Some((child, x)) = scaled_shift_count(func, &uses, inst, args[0], next)
                    && plan.is_free(child)
                    && !observes_flags()
                {
                    plan.claim(Cover::X86ScaledShiftCount, inst);
                    plan.cover(child);
                    plan.matches.insert(
                        inst,
                        Match {
                            machine: Machine::Lea,
                            args: vec![x, x],
                            shift: 0,
                        },
                    );
                    continue;
                }
                // The measured x86 recurrence is x * 3 + 7. Keep this
                // deliberately bounded to factor three: one LEA reads one live
                // input and replaces a single-use product plus constant add.
                if target == Target::X86
                    && op == BinaryOp::Iadd
                    && plan.enabled(Cover::X86LeaMul3)
                    && matches!(ty, Type::I32 | Type::I64)
                    // An aliased dead definition can still be in the layout.
                    && func.inst_results(inst).first().is_some_and(|&v| func.resolve(v) == v)
                {
                    for side in [0, 1] {
                        let product = func.resolve(args[side]);
                        if uses[product.index()] != 1 {
                            continue;
                        }
                        let Some(offset) = crate::fold::iconst(func, args[1 - side]) else {
                            continue;
                        };
                        // A 32-bit LEA keeps the low 32 result bits; a 64-bit
                        // LEA sign-extends disp32. Normalize only the i32 case.
                        let offset = if ty == Type::I32 {
                            i64::from(offset as i32)
                        } else {
                            offset
                        };
                        let Ok(displacement) = i32::try_from(offset) else {
                            continue;
                        };
                        let ValueDef::Result(child, _) = func.value_def(product) else {
                            continue;
                        };
                        if func.is_removed(child)
                            || func.inst_block(child) != block
                            || plan.covered(child)
                        {
                            continue;
                        }
                        // An unlocated root inherits the last emitted .loc,
                        // which may have changed between child and root. Do
                        // not erase a located child's executable source range.
                        match (func.inst_loc(child), func.inst_loc(inst)) {
                            (Some(_), None) => continue,
                            (Some(a), Some(b)) if a.file != b.file || a.line != b.line => continue,
                            _ => {}
                        }
                        let InstData::Binary {
                            op: BinaryOp::Imul,
                            args: inputs,
                        } = *func.inst_data(child)
                        else {
                            continue;
                        };
                        for constant_side in [1, 0] {
                            let Some(factor) = crate::fold::iconst(func, inputs[constant_side])
                            else {
                                continue;
                            };
                            let factor = if ty == Type::I32 {
                                i64::from(factor as i32)
                            } else {
                                factor
                            };
                            let input = func.resolve(inputs[1 - constant_side]);
                            if factor != 3 || func.value_type(input) != ty {
                                continue;
                            }
                            plan.claim(Cover::X86LeaMul3, inst);
                            plan.cover(child);
                            plan.matches.insert(
                                inst,
                                Match {
                                    machine: Machine::LeaMul3 { displacement },
                                    args: vec![input],
                                    shift: 1,
                                },
                            );
                            break;
                        }
                        if plan.matches.contains_key(&inst) {
                            break;
                        }
                    }
                    if plan.matches.contains_key(&inst) {
                        continue;
                    }
                }
                // (x & ((1 << k) - 1)) | (y << k) replaces the high bits of x.
                if target == Target::Aarch64
                    && op == BinaryOp::Or
                    && plan.enabled(Cover::Aarch64Bfi)
                    && matches!(ty, Type::I32 | Type::I64)
                {
                    let bits = if ty == Type::I32 { 32 } else { 64 };
                    for side in [0, 1] {
                        let child = |v: Value, expected| {
                            let v = func.resolve(v);
                            let ValueDef::Result(i, _) = func.value_def(v) else {
                                return None;
                            };
                            let InstData::Binary { op, args } = *func.inst_data(i) else {
                                return None;
                            };
                            (op == expected
                                && uses[v.index()] == 1
                                && !func.is_removed(i)
                                && func.inst_block(i) == block
                                && !plan.covered(i)
                                && same_debug_line(func, i, inst))
                            .then_some((i, args))
                        };
                        if let Some((and, [base, mask])) = child(args[side], BinaryOp::And)
                            && let Some((shl, [source, count])) =
                                child(args[1 - side], BinaryOp::Shl)
                            && let Some(shift) = crate::fold::iconst(func, count)
                            && let lsb = (shift as u8) & (bits - 1)
                            && lsb != 0
                            && crate::fold::iconst(func, mask) == Some(((1u64 << lsb) - 1) as i64)
                        {
                            plan.claim(Cover::Aarch64Bfi, inst);
                            plan.cover(and);
                            plan.cover(shl);
                            plan.matches.insert(
                                inst,
                                Match {
                                    machine: Machine::Bfi { lsb },
                                    args: vec![func.resolve(base), func.resolve(source)],
                                    shift: 0,
                                },
                            );
                            break;
                        }
                    }
                    if plan.matches.contains_key(&inst) {
                        continue;
                    }
                }
                // BIC and UBFX consume only single-use operands.
                // Masks wider than the remaining field deliberately fall back.
                if target == Target::Aarch64
                    && op == BinaryOp::And
                    && matches!(ty, Type::I32 | Type::I64)
                {
                    let bits = if ty == Type::I32 { 32u64 } else { 64 };
                    for side in [0, 1] {
                        let value = func.resolve(args[side]);
                        if uses[value.index()] != 1 {
                            continue;
                        }
                        let ValueDef::Result(child, _) = func.value_def(value) else {
                            continue;
                        };
                        if func.is_removed(child)
                            || func.inst_block(child) != block
                            || plan.covered(child)
                        {
                            continue;
                        }
                        let other = func.resolve(args[1 - side]);
                        let Some(raw_mask) = crate::fold::iconst(func, other) else {
                            // Keep immediate masks available for AND-immediate.
                            if let InstData::Unary {
                                op: UnaryOp::Bnot,
                                arg,
                            } = *func.inst_data(child)
                                && plan.is_free(child)
                                && same_debug_line(func, child, inst)
                            {
                                plan.cover(child);
                                plan.matches.insert(
                                    inst,
                                    Match {
                                        machine: Machine::Bic,
                                        args: vec![other, func.resolve(arg)],
                                        shift: 0,
                                    },
                                );
                                break;
                            }
                            continue;
                        };
                        if !plan.enabled(Cover::Aarch64Ubfx) {
                            continue;
                        }
                        let mask = raw_mask as u64 & (u64::MAX >> (64 - bits));
                        // A nonempty proper low run; all-ones remains a plain shift.
                        let width = mask.trailing_ones() as u64;
                        if width == 0 || width >= bits || mask != (1u64 << width) - 1 {
                            continue;
                        }
                        let InstData::Binary {
                            op: BinaryOp::Ushr,
                            args: inputs,
                        } = *func.inst_data(child)
                        else {
                            continue;
                        };
                        if func.value_type(func.resolve(inputs[0])) != ty {
                            continue;
                        }
                        let Some(raw_shift) = crate::fold::iconst(func, inputs[1]) else {
                            continue;
                        };
                        let lsb = raw_shift as u64 & (bits - 1);
                        if lsb + width > bits {
                            continue;
                        }
                        if !same_debug_line(func, child, inst) {
                            continue;
                        }
                        plan.claim(Cover::Aarch64Ubfx, inst);
                        plan.cover(child);
                        plan.matches.insert(
                            inst,
                            Match {
                                machine: Machine::Ubfx {
                                    lsb: lsb as u8,
                                    width: width as u8,
                                },
                                args: vec![func.resolve(inputs[0])],
                                shift: 0,
                            },
                        );
                        break;
                    }
                    if plan.matches.contains_key(&inst) {
                        continue;
                    }
                }
                'rules: for rule in RULES.iter().filter(|r| r.target == target && r.root == op) {
                    for &side in if rule.commute { &[1, 0][..] } else { &[1][..] } {
                        let value = func.resolve(args[side]);
                        if uses[value.index()] != 1 {
                            continue;
                        }
                        let ValueDef::Result(child, _) = func.value_def(value) else {
                            continue;
                        };
                        if func.is_removed(child)
                            || func.inst_block(child) != block
                            || plan.covered(child)
                        {
                            continue;
                        }
                        // Keep separately breakable source lines when explicit
                        // debug locations are present. Same-line expressions can fuse.
                        if !same_debug_line(func, child, inst) {
                            continue;
                        }
                        let InstData::Binary {
                            op: child_op,
                            args: child_args,
                        } = *func.inst_data(child)
                        else {
                            continue;
                        };
                        if child_op != rule.child {
                            continue;
                        }
                        let shift = match child_op {
                            BinaryOp::Rotl | BinaryOp::Rotr => {
                                if !plan.enabled(Cover::Aarch64RotateImmediate) {
                                    continue;
                                }
                                let Some((_, amount)) = aarch64_rotate_immediate(func, child)
                                else {
                                    continue;
                                };
                                plan.claim(Cover::Aarch64RotateImmediate, inst);
                                Some(amount)
                            }
                            BinaryOp::Shl | BinaryOp::Ushr => {
                                let Some(k) = crate::fold::iconst(func, child_args[1]) else {
                                    continue;
                                };
                                // IR masks shift counts by the operand width.
                                let child_ty = func.value_type(func.resolve(child_args[0]));
                                let k =
                                    (k as u64 & (child_ty.bytes().unwrap() as u64 * 8 - 1)) as u8;
                                if target == Target::X86 && k > 3 {
                                    continue;
                                }
                                Some(k)
                            }
                            _ => None,
                        };
                        // Immediate operands need no register at the root.
                        let a = func.resolve(args[1 - side]);
                        let b = func.resolve(child_args[0]);
                        let leaves = if shift.is_some() {
                            vec![a, b]
                        } else {
                            vec![a, b, func.resolve(child_args[1])]
                        };
                        plan.cover(child);
                        plan.matches.insert(
                            inst,
                            Match {
                                machine: rule.machine,
                                args: leaves,
                                shift: shift.unwrap_or(0),
                            },
                        );
                        break 'rules;
                    }
                }
            }
        }
        if target == Target::X86 && options.trees {
            plan.fold_memory_rhs(func, &uses);
            plan.fold_float_memory(func, &uses);
        }
        // Generate affinities only for instructions that survive selection.
        // Three-address fused instructions need no destructive-input copy.
        if options.register_hints {
            plan.hints.values.reserve(func.num_values());
        }
        for (_, inst) in func.layout_insts().filter(|_| options.register_hints) {
            if plan.covered(inst) {
                continue;
            }
            let Some(&result) = func.inst_results(inst).first() else {
                continue;
            };
            if !plan.matches.contains_key(&inst)
                && let Some(input) = generated_hint(target, func.inst_data(inst))
            {
                plan.hints.insert(result, func.resolve(input));
            }
        }
        if options.register_hints {
            // Edge copies have the same free-register preference as instruction
            // copies. Keep destructive-input hints first. Symmetric hints let
            // either definition win in scan order, including loop backedges;
            // the allocator still checks interference and call constraints.
            for (_, inst) in func.layout_insts() {
                for edge in func.inst_data(inst).branch_dests() {
                    for (&param, &arg) in func.block_params(edge.block).iter().zip(&edge.args) {
                        let arg = func.resolve(arg);
                        if param == arg {
                            continue;
                        }
                        if plan.hints.get(param).is_none() {
                            plan.hints.insert(param, arg);
                        }
                        if plan.hints.get(arg).is_none() {
                            plan.hints.insert(arg, param);
                        }
                    }
                }
            }
        }
        plan
    }

    /// Preserve the access position; only inert constants may separate
    /// the load and conversion. Run after address selection and before allocation.
    pub(crate) fn fold_extended_loads(&mut self, func: &Function, uses: &[u8], cover: Cover) {
        for block in func.blocks() {
            let mut previous = None;
            for &consumer in func.block_insts(block) {
                if matches!(func.inst_data(consumer), InstData::Iconst { .. }) {
                    // A constrained or separately located constant is a boundary.
                    if self.has_constraint(consumer)
                        || self.matches.contains_key(&consumer)
                        || self.conditions.contains_key(&consumer)
                        || func.is_removed(consumer)
                        || previous.is_some_and(|i| func.inst_loc(i) != func.inst_loc(consumer))
                    {
                        previous = None;
                    }
                    continue;
                }
                let candidate = previous;
                previous = Some(consumer);
                let Some(load) = candidate else { continue };
                let InstData::Load {
                    ty: ty @ (Type::I8 | Type::I16 | Type::I32),
                    addr,
                    flags,
                } = *func.inst_data(load)
                else {
                    continue;
                };
                let InstData::Convert {
                    op: op @ (ConvertOp::Sext | ConvertOp::Uext),
                    ty: Type::I32 | Type::I64,
                    arg,
                } = *func.inst_data(consumer)
                else {
                    continue;
                };
                let value = func.first_result(load);
                if flags.volatile
                    || func.resolve(arg) != value
                    || uses[value.index()] != 1
                    || [load, consumer].iter().any(|&i| {
                        func.is_removed(i)
                            || !self.is_free(i)
                            || func.inst_loc(i) != func.inst_loc(load)
                            || func.resolve(func.first_result(i)) != func.first_result(i)
                    })
                {
                    continue;
                }
                // Transfer all selected leaves, including indexed and symbolic
                // addresses. Never resurrect the covered address's SSA result.
                let operands = self.operands(func, load);
                self.claim(cover, consumer);
                self.set_operands(consumer, operands);
                let signed = op == ConvertOp::Sext;
                self.extended_loads
                    .insert(consumer, (func.resolve(addr), ty, signed));
                self.cover(load);
            }
        }
    }

    pub(crate) fn fold_memory_updates(
        &mut self,
        facts: &crate::kinds::FunctionFacts<'_>,
        fold_immediates: bool,
        allow_interleaved_adds: bool,
    ) {
        let (func, uses) = (facts.func, &facts.machine_uses);
        for block in func.blocks() {
            let insts = func.block_insts(block);
            for (end, &store) in insts.iter().enumerate() {
                let InstData::Store { addr, value, flags } = *func.inst_data(store) else {
                    continue;
                };
                if flags.volatile || !(flags.trap_ub || flags.notrap) || !self.is_free(store) {
                    continue;
                }
                let value = func.resolve(value);
                let ValueDef::Result(binary, 0) = func.value_def(value) else {
                    continue;
                };
                let InstData::Binary {
                    op,
                    args: [loaded, literal],
                } = *func.inst_data(binary)
                else {
                    continue;
                };
                let Some(immediate) = crate::fold::iconst(func, literal) else {
                    continue;
                };
                let loaded = func.resolve(loaded);
                let ValueDef::Result(load, 0) = func.value_def(loaded) else {
                    continue;
                };
                let InstData::Load {
                    ty,
                    addr: source,
                    flags,
                } = *func.inst_data(load)
                else {
                    continue;
                };
                if flags.volatile
                    || !(flags.trap_ub || flags.notrap)
                    || func.resolve(source) != func.resolve(addr)
                    || [load, binary]
                        .into_iter()
                        .any(|i| func.inst_block(i) != block || !self.is_free(i))
                {
                    continue;
                }
                let start = func.inst_index(load);
                let operation = func.inst_index(binary);
                // A scheduler can place a loop counter update between the
                // load and store. Plain integer adds and subtracts cannot
                // fault or touch memory. The use counts below rule out
                // any dependence on the loaded or updated value.
                let independent = |i| match func.inst_data(i) {
                    InstData::Iconst { .. } => true,
                    InstData::Binary {
                        op: BinaryOp::Iadd | BinaryOp::Isub,
                        ..
                    } => allow_interleaved_adds && self.is_free(i),
                    _ => false,
                };
                if end < start
                    || end - start > 5
                    || insts[start..=end].iter().any(|&i| {
                        func.inst_loc(i).is_some()
                            || (i != load && i != binary && i != store && !independent(i))
                    })
                {
                    continue;
                }
                let immediate = match ty {
                    Type::I8 => i32::from(immediate as i8),
                    Type::I16 => i32::from(immediate as i16),
                    Type::I32 => immediate as i32,
                    Type::I64 | Type::Ptr if let Ok(n) = i32::try_from(immediate) => n,
                    _ => continue,
                };
                let update = match (op, immediate) {
                    // Preserve the original increment lowering where flags
                    // can be observed and only the old pattern is enabled.
                    (BinaryOp::Iadd, 1)
                        if fold_immediates
                            || (end - start == 3
                                && operation == start + 2
                                && func.inst_results(insts[start + 1])
                                    == [func.resolve(literal)]
                                && uses[func.resolve(literal).index()] == 1) =>
                    {
                        MemoryUpdate::Increment
                    }
                    _ if !fold_immediates => continue,
                    (BinaryOp::Isub, 1) => MemoryUpdate::Decrement,
                    (BinaryOp::Iadd | BinaryOp::Ptradd, _) => {
                        MemoryUpdate::Immediate(Opcode::Add, immediate)
                    }
                    (BinaryOp::Isub, _) => MemoryUpdate::Immediate(Opcode::Sub, immediate),
                    (BinaryOp::And, _) => MemoryUpdate::Immediate(Opcode::And, immediate),
                    (BinaryOp::Or, _) => MemoryUpdate::Immediate(Opcode::Or, immediate),
                    (BinaryOp::Xor, _) => MemoryUpdate::Immediate(Opcode::Xor, immediate),
                    _ => continue,
                };
                let mut address = self.operands(func, store);
                address.retain(|&v| v != value);
                if uses[loaded.index()] == 1 && uses[value.index()] == 1 {
                    self.set_operands(store, address);
                    self.cover(load);
                    self.cover(binary);
                    self.claim(Cover::X86MemoryIncrement, store);
                    self.memory_update_stores.insert(store, update);
                } else if fold_immediates
                    && self.enabled(Cover::CompareBranch)
                    && let [between @ .., compare, branch] = &insts[end + 1..]
                    && between.iter().all(|&inst| {
                        matches!(func.inst_data(inst), InstData::Iconst { .. })
                            && func.inst_loc(inst).is_none()
                    })
                    && [*compare, *branch]
                        .into_iter()
                        .all(|inst| self.is_free(inst) && func.inst_loc(inst).is_none())
                    && !self.has_operand_override(*branch)
                    && let InstData::Brif { cond, .. } = *func.inst_data(*branch)
                    && let InstData::Icmp {
                        cond: cc @ (IntCC::Eq | IntCC::Ne),
                        args: [tested, zero],
                    } = *func.inst_data(*compare)
                    && func.resolve(cond) == func.first_result(*compare)
                    && uses[func.resolve(cond).index()] == 1
                    && crate::fold::iconst(func, zero) == Some(0)
                {
                    let tested = func.resolve(tested);
                    // Machine use counts saturate at two. Only the exact
                    // counts can distinguish these uses from a live result.
                    let uses = facts.raw_uses();
                    let (update, borrow) = match (tested, uses[loaded.index()], uses[value.index()])
                    {
                        (v, 2, 1) if v == loaded && op == BinaryOp::Isub && immediate == 1 => {
                            (MemoryUpdate::Immediate(Opcode::Sub, 1), true)
                        }
                        (v, 1, 2) if v == value => (update, false),
                        _ => continue,
                    };
                    // The tail crosses only integer literals. Emitting the
                    // update here puts its flags directly before the branch.
                    address.extend(self.operands(func, *branch).into_iter().skip(1));
                    self.set_operands(*branch, address);
                    self.claim(Cover::X86MemoryIncrement, *branch);
                    self.memory_update_branches.insert(
                        *branch,
                        MemoryUpdateBranch {
                            addr,
                            ty,
                            update,
                            compare: cc,
                            borrow,
                        },
                    );
                    for inst in [load, binary, store, *compare] {
                        self.cover(inst);
                    }
                }
            }
        }
    }

    /// Do this after address selection, so the load's selected address leaves
    /// (including a covered ptradd) move to the consumer before allocation.
    /// There is no intervening IR instruction, including a second memory read.
    /// Keep debug functions on their existing materialization/location path.
    fn fold_memory_rhs(&mut self, func: &Function, uses: &[u8]) {
        use keel_ir::VectorBinaryOp as V;
        if func.debug_loc.is_some()
            || !func.debug_vars.is_empty()
            || func.first_inst_loc().is_some()
        {
            return;
        }
        for block in func.blocks() {
            for pair in func.block_insts(block).windows(2) {
                let [load, consumer] = [pair[0], pair[1]];
                let InstData::Load { ty, addr, flags } = *func.inst_data(load) else {
                    continue;
                };
                let scalar = matches!(ty, Type::I8 | Type::I16 | Type::I32 | Type::I64);
                let (args, binary) = match *func.inst_data(consumer) {
                    InstData::Icmp { args, .. }
                        if scalar && self.enabled(Cover::X86CompareMemory) =>
                    {
                        (args, false)
                    }
                    // Only single-instruction recipes retained after legalization.
                    // YMM multiplies and variable shifts need register operands.
                    InstData::VectorBinary { op, args }
                        if self.enabled(Cover::X86BinaryMemory)
                            && ty.vector().is_some_and(|v| {
                                v.lane_type().is_int()
                                    && match op {
                                        V::Iadd | V::Isub | V::And | V::Or | V::Xor => {
                                            matches!(v.bytes(), 32 | 64)
                                        }
                                        V::Imul | V::Smin | V::Smax | V::Umin | V::Umax => {
                                            v.bytes() == 64
                                        }
                                        _ => false,
                                    }
                            }) =>
                    {
                        (args, true)
                    }
                    InstData::Binary { op, args }
                        if scalar
                            && self.enabled(Cover::X86BinaryMemory)
                            && (matches!(
                                op,
                                BinaryOp::Iadd
                                    | BinaryOp::Isub
                                    | BinaryOp::And
                                    | BinaryOp::Or
                                    | BinaryOp::Xor
                            ) || (op == BinaryOp::Imul && ty != Type::I8)) =>
                    {
                        (args, true)
                    }
                    _ => continue,
                };
                let value = func.inst_results(load)[0];
                let result = func.inst_results(consumer)[0];
                if flags.volatile
                    || func.resolve(value) != value
                    || func.resolve(result) != result
                    || func.resolve(args[1]) != value
                    || uses[value.index()] != 1
                    || self.covered(load)
                    || self.covered(consumer)
                    || self.matches.contains_key(&consumer)
                {
                    continue;
                }
                let mut operands = vec![func.resolve(args[0])];
                operands.extend(self.operands(func, load));
                self.set_operands(consumer, operands);
                if binary {
                    self.claim(Cover::X86BinaryMemory, consumer);
                    self.binary_memory.insert(consumer, addr);
                } else {
                    self.claim(Cover::X86CompareMemory, consumer);
                    self.compare_memory.insert(consumer, addr);
                }
                self.cover(load);
            }
        }
    }
}

impl Selection {
    /// Use a scalar float load as the memory operand of the arithmetic below
    /// it. The load may move past a few instructions that only compute.
    fn fold_float_memory(&mut self, func: &Function, uses: &[u8]) {
        const WINDOW: usize = 4;
        if !self.enabled(Cover::X86BinaryMemory)
            || func.debug_loc.is_some()
            || !func.debug_vars.is_empty()
            || func.first_inst_loc().is_some()
        {
            return;
        }
        for block in func.blocks() {
            let insts = func.block_insts(block);
            for (at, &consumer) in insts.iter().enumerate() {
                let InstData::Binary { op, args } = *func.inst_data(consumer) else {
                    continue;
                };
                let commutes = match op {
                    BinaryOp::Fadd | BinaryOp::Fmul => true,
                    BinaryOp::Fsub | BinaryOp::Fdiv => false,
                    _ => continue,
                };
                let args = args.map(|v| func.resolve(v));
                if !matches!(func.value_type(args[0]), Type::F32 | Type::F64)
                    || !self.is_free(consumer)
                {
                    continue;
                }
                let loaded = |value: Value| {
                    let ValueDef::Result(load, 0) = func.value_def(value) else {
                        return None;
                    };
                    let InstData::Load { addr, flags, .. } = *func.inst_data(load) else {
                        return None;
                    };
                    let between = insts[at.saturating_sub(WINDOW)..at]
                        .iter()
                        .rposition(|&i| i == load)
                        .map(|i| &insts[at.saturating_sub(WINDOW) + i + 1..at])?;
                    // The access keeps its place among other accesses.
                    let computes = |&i: &Inst| match *func.inst_data(i) {
                        InstData::Iconst { .. } | InstData::Fconst { .. } => true,
                        InstData::Convert { .. } | InstData::Unary { .. } => !flags.volatile,
                        InstData::Binary { op, .. } => {
                            !flags.volatile
                                && !matches!(
                                    op,
                                    BinaryOp::Udiv
                                        | BinaryOp::Sdiv
                                        | BinaryOp::Urem
                                        | BinaryOp::Srem
                                )
                        }
                        InstData::Load { flags: other, .. } => !flags.volatile && !other.volatile,
                        _ => false,
                    };
                    (uses[value.index()] == 1 && self.is_free(load) && between.iter().all(computes))
                        .then_some((load, addr))
                };
                let sides = [(args[0], args[1]), (args[1], args[0])];
                let Some((other, load, addr)) = sides[..1 + usize::from(commutes)]
                    .iter()
                    .find_map(|&(other, value)| loaded(value).map(|(load, at)| (other, load, at)))
                else {
                    continue;
                };
                let mut operands = vec![other];
                operands.extend(self.operands(func, load));
                self.set_operands(consumer, operands);
                self.claim(Cover::X86BinaryMemory, consumer);
                self.binary_memory.insert(consumer, addr);
                self.cover(load);
            }
        }
    }
}

/// Match ((x & mask) << 1) used only as a variable shift or rotate count.
/// The hardware observes five or six low bits. Doubling supplies the low
/// zero, so the mask need only preserve four or five bits of x.
fn scaled_shift_count(
    func: &Function,
    uses: &[u8],
    double: Inst,
    masked: Value,
    next: Inst,
) -> Option<(Inst, Value)> {
    let InstData::Binary {
        op: BinaryOp::Shl | BinaryOp::Ushr | BinaryOp::Sshr | BinaryOp::Rotl | BinaryOp::Rotr,
        args: [value, amount],
    } = *func.inst_data(next)
    else {
        return None;
    };
    let count = func.first_result(double);
    let masked = func.resolve(masked);
    if func.resolve(amount) != count || uses[count.index()] != 1 || uses[masked.index()] != 1 {
        return None;
    }
    // The IR permits a count of a different width from the shifted value.
    let needed = match func.value_type(func.resolve(value)) {
        Type::I32 => 15,
        Type::I64 => 31,
        _ => return None,
    };
    let ValueDef::Result(and, 0) = func.value_def(masked) else {
        return None;
    };
    let InstData::Binary {
        op: BinaryOp::And,
        args: [x, mask],
    } = *func.inst_data(and)
    else {
        return None;
    };
    if func.inst_block(and) != func.inst_block(double)
        || crate::fold::iconst(func, mask)? & needed != needed
        || crate::fold::iconst(func, x).is_some()
        || !func.debug_vars.is_empty()
        || func.first_inst_loc().is_some()
    {
        return None;
    }
    Some((and, func.resolve(x)))
}

/// Whether fusing `child` into `root` preserves debug line attribution:
/// distinct explicit lines never merge, and a located child never merges
/// into an unlocated root (which inherits whichever `.loc` precedes it).
fn same_debug_line(func: &Function, child: Inst, root: Inst) -> bool {
    match (func.inst_loc(child), func.inst_loc(root)) {
        (Some(_), None) => false,
        (Some(a), Some(b)) => a.file == b.file && a.line == b.line,
        _ => true,
    }
}

#[cfg(test)]
mod extended_load_tests {
    use super::*;
    const SOURCE: &str = "func @f(ptr,i64,i8,i32) {\nblock0(v0:ptr,v1:i64,v2:i8,v3:i32):\n v4 = load.i8 v0\n v5 = sext.i32 v4\n return\n}\n";
    #[test]
    fn boundaries_and_selected_address_leaves() {
        for at in 0..2 {
            for boundary in 0..6 {
                let mut m = keel_ir::parse(SOURCE).unwrap();
                let f = &mut m.functions[0];
                let pair: Vec<_> = f.layout_insts().take(2).map(|(_, i)| i).collect();
                let mut s = Selection::default();
                match boundary {
                    0 => s.claim(Cover::ZeroTest, pair[at]),
                    1 => s.cover(pair[at]),
                    2 => {
                        s.matches.insert(
                            pair[at],
                            Match {
                                machine: Machine::Lea,
                                args: vec![],
                                shift: 0,
                            },
                        );
                    }
                    3 => s.set_constraint(
                        pair[at],
                        ValuePart::low(f.first_result(pair[at])),
                        OperandKind::Def,
                        Constraint::Register,
                    ),
                    4 => f.replace_all_uses(f.first_result(pair[at]), Value::new(at + 2)),
                    _ => f.set_inst_loc(
                        pair[at],
                        Some(keel_ir::SourceLoc {
                            file: keel_ir::SourceFile::new(0),
                            line: 1,
                            col: 1,
                            scope: None,
                        }),
                    ),
                }
                s.fold_extended_loads(f, &crate::fold::use_counts(f), Cover::X86ExtendedLoad);
                assert!(s.extended_loads.is_empty(), "{at} {boundary}");
            }
        }
        let m = keel_ir::parse(SOURCE).unwrap();
        let f = &m.functions[0];
        let pair: Vec<_> = f.layout_insts().take(2).map(|(_, i)| i).collect();
        let mut s = Selection::default();
        let leaves = vec![Value::new(0), Value::new(1)];
        s.set_operands(pair[0], leaves.clone());
        s.fold_extended_loads(f, &crate::fold::use_counts(f), Cover::X86ExtendedLoad);
        assert!(s.covered(pair[0]));
        assert_eq!(s.operands(f, pair[1]), leaves);
    }

    #[test]
    fn located_child_is_not_fused_into_unlocated_root() {
        let loc = Some(keel_ir::SourceLoc {
            file: keel_ir::SourceFile::new(0),
            line: 10,
            col: 1,
            scope: None,
        });

        // ZeroTest: located icmp/uext must not fuse into unlocated icmp.eq 0.
        let mut m = keel_ir::parse(
            "func @zt(i64, i64) -> i8 {
block0(v0: i64, v1: i64):
 v2 = icmp.slt v0, v1
 v3 = uext.i32 v2
 v4 = iconst.i32 0
 v5 = icmp.eq v3, v4
 return v5
}",
        )
        .unwrap();
        let f = &mut m.functions[0];
        let insts: Vec<_> = f.layout_insts().map(|(_, i)| i).collect();
        f.set_inst_loc(insts[0], loc);
        let s = Selection::compute(f, Target::X86);
        assert!(
            !s.covered(insts[0]),
            "ZeroTest fused located child into unlocated root"
        );

        // OffsetAddress: located ptradd must not fuse into unlocated load.
        let mut m = keel_ir::parse(
            "func @oa(ptr) -> i64 {
block0(v0: ptr):
 v1 = iconst.i64 16
 v2 = ptradd v0, v1
 v3 = load.i64 v2
 return v3
}",
        )
        .unwrap();
        let f = &mut m.functions[0];
        let insts: Vec<_> = f.layout_insts().map(|(_, i)| i).collect();
        f.set_inst_loc(insts[1], loc);
        let s = Selection::compute(f, Target::Aarch64);
        assert!(
            !s.covered(insts[1]),
            "OffsetAddress fused located child into unlocated root"
        );

        // Aarch64Ubfx: located ushr must not fuse into unlocated and.
        let mut m = keel_ir::parse(
            "func @ubfx(i64) -> i64 {
block0(v0: i64):
 v1 = iconst.i64 4
 v2 = ushr v0, v1
 v3 = iconst.i64 255
 v4 = and v2, v3
 return v4
}",
        )
        .unwrap();
        let f = &mut m.functions[0];
        let insts: Vec<_> = f.layout_insts().map(|(_, i)| i).collect();
        f.set_inst_loc(insts[1], loc);
        let s = Selection::compute(f, Target::Aarch64);
        assert!(
            !s.covered(insts[1]),
            "Aarch64Ubfx fused located child into unlocated root"
        );

        // RULES: located imul/shl must not fuse into unlocated iadd.
        let mut m = keel_ir::parse(
            "func @madd(i64, i64, i64) -> i64 {
block0(v0: i64, v1: i64, v2: i64):
 v3 = imul v0, v1
 v4 = iadd v2, v3
 return v4
}",
        )
        .unwrap();
        let f = &mut m.functions[0];
        let insts: Vec<_> = f.layout_insts().map(|(_, i)| i).collect();
        f.set_inst_loc(insts[0], loc);
        let s = Selection::compute(f, Target::Aarch64);
        assert!(
            !s.covered(insts[0]),
            "RULES fused located child into unlocated root"
        );
    }
}
