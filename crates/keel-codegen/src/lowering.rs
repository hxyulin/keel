//! Lowering shared by the native backends: allocated operand locations,
//! block-argument edge copies, switch case plans and call classification.
//! Each backend keeps its own instruction selection and emission.
use crate::metadata::{Expression, Sink};
use crate::regalloc::{Allocation, Loc, OperandKind, Transfer, ValuePart};
use crate::select::Selection;
use keel_ir::fxhash::FxHashMap;
use keel_ir::{
    BinaryOp, BlockCall, CallArgs, ConvertOp, Function, Inst, InstData, IntCC, Intrinsic, PhysReg,
    Signature, Type, Value, ValueDef,
};
use std::fmt::Write;

/// Render numbered operands and percent escapes. x86 supplies the expansion of `%=`.
pub(crate) fn asm_template(
    template: &str,
    operands: usize,
    unique: Option<u64>,
    mut render: impl FnMut(&mut String, usize, Option<char>) -> Result<(), String>,
) -> Result<String, String> {
    let mut text = String::new();
    let mut chars = template.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '%' || chars.next_if_eq(&'%').is_some() {
            text.push(c);
            continue;
        }
        if let Some(unique) = unique
            && chars.next_if_eq(&'=').is_some()
        {
            write!(text, "{unique}").unwrap();
            continue;
        }
        let modifier = chars.next_if(char::is_ascii_alphabetic);
        let delimited = chars.next_if_eq(&'[').is_some();
        let digits: String = std::iter::from_fn(|| chars.next_if(char::is_ascii_digit)).collect();
        if delimited && chars.next() != Some(']') {
            return Err(if unique.is_some() {
                "unclosed asm operand reference".into()
            } else {
                "bracketed asm operand must end with `]`".into()
            });
        }
        let index: usize = digits.parse().map_err(|_| {
            if unique.is_some() {
                "asm % requires an operand number, %% or %="
            } else {
                "`%` must be followed by an operand number, or be `%%`"
            }
        })?;
        if index >= operands {
            return Err(if unique.is_some() {
                "asm operand reference out of range".into()
            } else {
                format!("`%{index}`: the asm has only {operands} operand(s)")
            });
        }
        render(&mut text, index, modifier)?;
    }
    Ok(text)
}

/// Each physical register gets one initialization from the widest input assigned to it.
pub(crate) fn asm_initializers(
    func: &Function,
    args: &[Value],
    registers: &[Option<PhysReg>],
    mut check: impl FnMut(PhysReg, usize, usize) -> Result<(), String>,
) -> Result<Vec<(PhysReg, usize)>, String> {
    let mut initializers: Vec<(PhysReg, usize)> = Vec::new();
    let width = |value| func.value_type(func.resolve(value)).bytes().unwrap_or(8);
    for (index, &arg) in args.iter().enumerate() {
        let Some(reg) = registers[index] else {
            continue;
        };
        if let Some((_, previous)) = initializers.iter_mut().find(|(r, _)| *r == reg) {
            check(reg, *previous, index)?;
            if width(arg) > width(args[*previous]) {
                *previous = index;
            }
        } else {
            initializers.push((reg, index));
        }
    }
    Ok(initializers)
}

/// Dispatch the instruction families shared by both native backends.
/// The caller supplies arms for forms with target-specific entry points.
macro_rules! dispatch_instruction {
    ($compiler:ident, $inst:ident, $result:ident, $data:expr, { $($pattern:pat => $body:expr,)* }) => {{
        use keel_ir::InstData::*;
        match $data {
            $($pattern => $body,)*
            VectorIcmp { .. } | VectorSelect { .. } | VectorBinary { .. } | VectorReduce { .. }
            | VectorUnary { .. } | VectorSplat { .. } | VectorShuffle { .. } | VectorExtract { .. }
            | VectorInsert { .. } | VectorFcmp { .. } => $compiler.vector_inst($inst, $result),
            Iconst { .. } | F80const { .. } | Fconst { .. } | SymbolAddr { .. } | StackAddr { .. } =>
                $compiler.constant_inst($inst, $result),
            ref null if crate::fold::null_input($compiler.func, null).is_some() =>
                $compiler.constant_inst($inst, $result),
            Unary { .. } | Binary { .. } | Fma { .. } | Overflow { .. } | Select { .. }
            | Convert { .. } | Icmp { .. } | Fcmp { .. } => $compiler.scalar_inst($inst, $result),
            Load { .. } | Store { .. } | AtomicLoad { .. } | AtomicStore { .. } | AtomicRmw { .. }
            | AtomicCas { .. } | Fence { .. } => $compiler.memory_inst($inst, $result),
            Call { .. } | ReturnCall { .. } | ReturnCallIndirect { .. } | CallIndirect { .. }
            | Jump { .. } | Brif { .. } | Switch { .. } | Trap | Return { .. } =>
                $compiler.control_inst($inst, $result),
        }
    }};
}
pub(crate) use dispatch_instruction;

/// Shared ownership checks and destinations for scalar constants and addresses.
macro_rules! lower_constant {
    ($compiler:ident, $inst:ident, $result:ident, $materialize:ident, {
        $($pattern:pat => $body:expr,)*
    }) => {{
        use keel_ir::InstData::*;
        match *$compiler.func.inst_data($inst) {
            StackAddr { .. } | SymbolAddr { .. } | Iconst { .. } | Convert { .. }
                if $result.is_some_and(|r| {
                    $compiler.folded_values.contains(&r)
                        || matches!($compiler.defined(r), Some(crate::regalloc::Loc::Remat(_)))
                }) => {}
            Iconst { ty, imm } => {
                let d = $compiler.def_reg($result);
                $compiler.$materialize(d, imm, ty);
                $compiler.def_done($result, d);
            }
            // A null pointer.
            Convert { .. } => {
                let d = $compiler.def_reg($result);
                $compiler.$materialize(d, 0, keel_ir::Type::I64);
                $compiler.def_done($result, d);
            }
            SymbolAddr { symbol } => {
                let d = $compiler.def_reg($result);
                $compiler.materialize_symbol(d, symbol);
                $compiler.def_done($result, d);
            }
            StackAddr { slot } => {
                let d = $compiler.def_reg($result);
                $compiler.stack_address(d, slot);
                $compiler.def_done($result, d);
            }
            $($pattern => $body,)*
            _ => unreachable!("not a constant or address"),
        }
    }};
}
pub(crate) use lower_constant;

/// Scalar instructions use the same result lifecycle on both targets.
macro_rules! lower_scalar {
    ($compiler:ident, $inst:ident, $result:ident, {
        $($pattern:pat $(if $guard:expr)? => $body:expr,)*
    }) => {{
        use keel_ir::InstData::*;
        match *$compiler.func.inst_data($inst) {
            Icmp { .. } | Fcmp { .. }
                if $result.is_some_and(|r| $compiler.fused_compares.contains(&r)) => {}
            Unary { op, arg } => {
                let d = if op.is_float() {
                    let d = $compiler.def_freg($result);
                    $compiler.float_unary($inst, op, arg, d);
                    d
                } else {
                    let d = $compiler.def_reg($result);
                    $compiler.unary(op, arg, d);
                    d
                };
                $compiler.def_done($result, d);
            }
            Binary { op, args } if op.is_float() => {
                let d = $compiler.def_freg($result);
                $compiler.float_binary($inst, op, args, d);
                $compiler.def_done($result, d);
            }
            $($pattern $(if $guard)? => $body,)*
            Binary { op, args } => {
                let d = $compiler.def_reg($result);
                $compiler.binary($inst, op, args, d);
                $compiler.def_done($result, d);
            }
            Overflow { op, args } => $compiler.overflow($inst, op, args),
            Convert { op, ty, arg } if ty.is_float() || $compiler.ty(arg).is_float() || matches!(op,keel_ir::ConvertOp::Fpext|keel_ir::ConvertOp::Fptrunc) => {
                $compiler.float_convert($inst, op, ty, arg, $result);
            }
            Convert { op, ty, arg } => {
                let d = $compiler.def_reg($result);
                $compiler.convert_int(op, ty, arg, d);
                $compiler.def_done($result, d);
            }
            Icmp { .. } | Fcmp { .. } => {
                let d = $compiler.def_reg($result);
                $compiler.compare_result($inst, d);
                $compiler.def_done($result, d);
            }
            _ => unreachable!("not a scalar operation"),
        }
    }};
}
pub(crate) use lower_scalar;

macro_rules! impl_edge_copies {
    ($compiler:ident) => {
        impl<'a> $crate::lowering::EdgeCopies<'a> for $compiler<'a> {
            fn func(&self) -> &'a Function {
                self.func
            }
            fn allocation(&self) -> &Allocation {
                &self.alloc
            }
            fn allocation_index(&self) -> Option<usize> {
                self.allocation_index
            }
            fn current_inst(&self) -> Option<Inst> {
                self.current_inst
            }
            fn copy_buffer(&mut self) -> &mut Vec<(Loc, Loc)> {
                &mut self.copies
            }
            fn emit_parallel_copy(&mut self, moves: &[(Loc, Loc)]) {
                self.parallel_copy(moves);
            }
        }
    };
}
pub(crate) use impl_edge_copies;

/// Operand locations and edge copies, read from a backend's allocation.
pub(crate) trait EdgeCopies<'a> {
    fn func(&self) -> &'a Function;
    fn allocation(&self) -> &Allocation;
    /// The allocator's index of the instruction being lowered.
    fn allocation_index(&self) -> Option<usize>;
    /// The instruction being lowered; a terminator when edges are lowered.
    fn current_inst(&self) -> Option<Inst>;
    /// A reusable buffer for edge copies.
    fn copy_buffer(&mut self) -> &mut Vec<Transfer>;
    /// Emits `moves`, each `(dst, src)`, as if they all happened at once.
    fn emit_parallel_copy(&mut self, moves: &[Transfer]);

    fn ty(&self, value: Value) -> Type {
        self.func().value_type(self.func().resolve(value))
    }

    fn loc(&self, value: Value) -> Loc {
        self.allocation()
            .operand_loc(
                self.allocation_index(),
                ValuePart::low(self.func().resolve(value)),
                OperandKind::Use,
            )
            .expect("operand in reachable code is allocated")
    }
    fn hi(&self, value: Value) -> Loc {
        self.allocation()
            .operand_loc(
                self.allocation_index(),
                ValuePart::high(self.func().resolve(value)),
                OperandKind::Use,
            )
            .expect("operand in reachable code is allocated")
    }
    fn defined(&self, value: Value) -> Option<Loc> {
        self.allocation().operand_loc(
            self.allocation_index(),
            ValuePart::low(value),
            OperandKind::Def,
        )
    }
    fn defined_hi(&self, value: Value) -> Option<Loc> {
        self.allocation().operand_loc(
            self.allocation_index(),
            ValuePart::high(value),
            OperandKind::Def,
        )
    }
    /// Where an edge of the terminator being lowered reads `arg`.
    fn edge_arg(&self, arg: Value, high: bool) -> Loc {
        let value = self.func().resolve(arg);
        self.allocation()
            .edge_arg_loc(
                self.func(),
                self.current_inst().expect("edge in a terminator"),
                self.allocation_index(),
                ValuePart { value, high },
            )
            .expect("operand in reachable code is allocated")
    }
    fn edge_moves(&self, successor: usize) -> &[Transfer] {
        self.allocation().edits.edge(
            self.current_inst().expect("edge in a terminator"),
            successor,
        )
    }

    #[inline]
    fn with_instruction_moves(&mut self, lower: impl FnOnce(&mut Self)) {
        if let Some(index) = self.allocation_index() {
            self.allocation_moves(index, true);
        }
        lower(self);
        if let Some(index) = self.allocation_index() {
            self.allocation_moves(index, false);
        }
    }

    // Keep transfer cloning and cycle resolution out of the main lowering loop.
    fn allocation_moves(&mut self, index: usize, before: bool) {
        let edit = self.allocation().edits.instruction(index);
        let moves = if before { &edit.before } else { &edit.after };
        if !moves.is_empty() {
            let moves = moves.clone();
            self.emit_parallel_copy(&moves);
        }
    }

    /// Copy several results together because their destinations can overlap the ABI registers.
    fn copy_call_results(&mut self, inst: Inst, registers: Vec<Loc>) {
        let moves: Vec<_> = self
            .func()
            .inst_results(inst)
            .iter()
            .zip(registers)
            .filter_map(|(&value, src)| self.defined(value).map(|dst| (dst, src)))
            .collect();
        self.emit_parallel_copy(&moves);
    }

    /// Whether an edge can branch directly without executing any copies.
    /// Include allocator transfers and both halves of wide block arguments;
    /// parameters without locations are aliases and need no copy.
    fn block_args_noop(&self, call: &BlockCall, successor: usize) -> bool {
        let alloc = self.allocation();
        self.edge_moves(successor)
            .iter()
            .all(|(dst, src)| dst == src)
            && self
                .func()
                .block_params(call.block)
                .iter()
                .zip(&call.args)
                .all(|(&param, &arg)| {
                    let low = alloc.param_loc(call.block, ValuePart::low(param));
                    let high = alloc.param_loc(call.block, ValuePart::high(param));
                    low.is_none_or(|dst| dst == self.edge_arg(arg, false))
                        && high.is_none_or(|dst| dst == self.edge_arg(arg, true))
                })
    }

    /// Copies block-call arguments into the target's parameters, all at
    /// once (`jump block1(v4, v3)` may swap two parameters).
    fn block_args(&mut self, call: &BlockCall, successor: usize) {
        let params = self.func().block_params(call.block);
        let mut moves = std::mem::take(self.copy_buffer());
        moves.extend_from_slice(self.edge_moves(successor));
        for (&param, &arg) in params.iter().zip(&call.args) {
            // A parameter with no location is an alias, never read.
            let alloc = self.allocation();
            let Some(dst) = alloc.param_loc(call.block, ValuePart::low(param)) else {
                continue;
            };
            let hi = alloc.param_loc(call.block, ValuePart::high(param));
            moves.push((dst, self.edge_arg(arg, false)));
            if let Some(hi) = hi {
                moves.push((hi, self.edge_arg(arg, true)));
            }
        }
        self.emit_parallel_copy(&moves);
        moves.clear();
        *self.copy_buffer() = moves;
    }
}

pub(crate) fn call_operands(func: &Function, inst: Inst) -> Option<(&CallArgs, &Signature)> {
    func.inst_data(inst)
        .call_args()
        .zip(func.call_signature(inst))
}

pub(crate) fn prefer_argument_registers(
    func: &Function,
    selection: &mut Selection,
    args: &[Value],
    registers: impl Iterator<Item = Option<Loc>>,
) {
    for (&value, register) in args.iter().zip(registers) {
        if let Some(register) = register {
            selection.prefer_abi_gpr(func, value, register);
        }
    }
}

/// Collect preferences in layout order because the first use breaks ties.
pub(crate) fn prefer_call_registers(
    func: &Function,
    selection: &mut Selection,
    entry_registers: impl Iterator<Item = Option<Loc>>,
    result_register: Loc,
    multiple_results: impl Fn(&Signature) -> Option<Vec<Loc>>,
    mut call_arguments: impl FnMut(&mut Selection, Inst, &CallArgs, &Signature),
) {
    if let Some(entry) = func.entry_block() {
        prefer_argument_registers(func, selection, func.block_params(entry), entry_registers);
    }
    for (_, inst) in func.layout_insts() {
        let (sig, values) = match func.inst_data(inst) {
            InstData::Return { args } => (&func.sig, args.as_slice()),
            InstData::Invoke { .. } if selection.landing_pad_gprs == 0 => continue,
            _ => {
                let Some((args, sig)) = call_operands(func, inst) else {
                    continue;
                };
                call_arguments(selection, inst, args, sig);
                (sig, func.inst_results(inst))
            }
        };
        if sig.returns.len() == 1 {
            for &value in values {
                selection.prefer_abi_gpr(func, value, result_register);
            }
        } else if sig.returns.len() > 1
            && let Some(locs) = multiple_results(sig)
        {
            for (&value, loc) in values.iter().zip(locs) {
                selection.prefer_abi_gpr(func, value, loc);
            }
        }
    }
}

pub(crate) enum BranchTarget<'a> {
    Block(keel_ir::Block),
    Label(&'a str),
}

pub(crate) struct SwitchTarget {
    pub label: String,
    pub copies: bool,
}

// Keep the edge-copy sequence identical while each backend emits its own branches.
macro_rules! control_edges {
    ($condition:ty) => {
        fn jump_successor(&mut self, inst: keel_ir::Inst, dest: &keel_ir::BlockCall) {
            self.block_args(dest, 0);
            if self.emit_dispatch_tail(inst) {
                return;
            }
            if self.next_block == Some(dest.block) && self.source_locs.keeps_jump(inst) {
                self.jump_edge(BranchTarget::Block(dest.block));
            } else {
                self.branch_unless_next(dest.block);
            }
        }

        fn fused_branch_source(&self, cond: keel_ir::Value) -> Option<keel_ir::Inst> {
            let value = self.func.resolve(cond);
            match self.func.value_def(value) {
                keel_ir::ValueDef::Result(inst, _) if self.fused_compares.contains(&value) => {
                    Some(inst)
                }
                _ => None,
            }
        }

        fn prepare_switch(
            &mut self,
            inst: keel_ir::Inst,
            arg: keel_ir::Value,
            cases: &[i64],
            scratch: u8,
            allow_large_padding: bool,
        ) -> (keel_ir::Type, u8, crate::lowering::SwitchPlan, bool) {
            let ty = self.ty(arg);
            // Compare the zero-extended bits with the cases as unsigned bits.
            let mask = u64::MAX >> (64 - 8 * ty.bytes().expect("switch integer"));
            let register = self.use_reg(arg, scratch);
            let register = self.extend(scratch, register, ty, false);
            let mut plan = crate::lowering::SwitchPlan::new(cases, mask);
            let bounded = self
                .selection
                .switch_bounds
                .get(&inst)
                .is_some_and(|&range| plan.bound(range, allow_large_padding));
            (ty, register, plan, bounded)
        }

        fn block_label(&self, block: Block) -> String {
            crate::text::block_label(self.local_prefix(), &self.func.name, block)
        }

        fn local_label(
            &self,
            inst: impl std::fmt::Display,
            suffix: impl std::fmt::Display,
        ) -> String {
            format!("{}{}_{inst}_{suffix}", self.local_prefix(), self.func.name)
        }

        fn inst_label(&self, inst: Inst, suffix: &str) -> String {
            self.local_label(self.func.inst_name(inst), suffix)
        }

        /// The loop of the current call's struct copy to frame offset `to`.
        fn copy_label(&self, to: impl std::fmt::Display) -> String {
            let inst = self.current_inst.expect("a struct copy belongs to a call");
            self.inst_label(inst, &format!("copy{to}"))
        }

        fn brif_edges(&mut self, inst: Inst, dests: &[BlockCall; 2], condition: $condition) {
            let next = self.next_block;
            let [then_order, else_order] = [0, 1].map(|i| self.emitted[dests[i].block.index()]);
            let then_noop = self.block_args_noop(&dests[0], 0);
            // Branch directly to an edge with no copies. When both edges are
            // available, prefer a false fallthrough, then the back edge of the
            // innermost loop: the other edge needs a second branch.
            let direct = if then_noop && (next == Some(dests[1].block) || then_order > else_order) {
                Some(0)
            } else if self.block_args_noop(&dests[1], 1) {
                Some(1)
            } else {
                then_noop.then_some(0)
            };
            let fallthrough = if let Some(edge) = direct {
                self.conditional_edge(condition, edge == 0, BranchTarget::Block(dests[edge].block));
                1 - edge
            } else {
                // The edge whose block comes next goes last and falls through.
                let last = usize::from(next != Some(dests[0].block));
                let pad = self.local_label(self.func.inst_name(inst), "else");
                self.conditional_edge(condition, last == 0, BranchTarget::Label(&pad));
                self.block_args(&dests[1 - last], 1 - last);
                self.jump_edge(BranchTarget::Block(dests[1 - last].block));
                self.out.label(pad);
                last
            };
            self.block_args(&dests[fallthrough], fallthrough);
            self.branch_unless_next(dests[fallthrough].block);
        }

        fn switch_targets(
            &self,
            inst: impl std::fmt::Display + Copy,
            dests: &[BlockCall],
        ) -> Vec<crate::lowering::SwitchTarget> {
            dests
                .iter()
                .enumerate()
                .map(|(i, dest)| {
                    let copies = !self.block_args_noop(dest, i);
                    let label = if copies {
                        self.local_label(inst, format_args!("edge{i}"))
                    } else {
                        self.block_label(dest.block)
                    };
                    crate::lowering::SwitchTarget { label, copies }
                })
                .collect()
        }

        fn switch_default(&mut self, block: Block, targets: &[crate::lowering::SwitchTarget]) {
            // The default can fall through only when no case pads intervene.
            if targets.iter().any(|target| target.copies) {
                self.jump_edge(BranchTarget::Label(&targets[0].label));
            } else {
                self.branch_unless_next(block);
            }
        }

        fn switch_pads(
            &mut self,
            dests: &[BlockCall],
            targets: Vec<crate::lowering::SwitchTarget>,
            aliases: Option<&[usize]>,
        ) {
            for (i, (dest, target)) in dests.iter().zip(targets).enumerate() {
                if target.copies && aliases.is_none_or(|edges| edges[i] == i) {
                    self.out.label(target.label);
                    self.block_args(dest, i);
                    self.jump_edge(BranchTarget::Block(dest.block));
                }
            }
        }
    };
}
pub(crate) use control_edges;

macro_rules! copy_abi_results {
    ($abi:ident, $sret:ty) => {
        fn call_results(
            &mut self,
            inst: keel_ir::Inst,
            sig: &keel_ir::Signature,
            result: Option<keel_ir::Value>,
            sret: Option<$sret>,
        ) {
            if sig.returns.len() <= 1 {
                return self.call_result(result, sret);
            }
            self.copy_call_results(
                inst,
                $abi::multi_result_locs(sig).expect("preflight checked it"),
            );
        }

        fn copy_return_values(&mut self, args: &[keel_ir::Value]) {
            let regs = $abi::multi_result_locs(&self.func.sig).expect("preflight checked it");
            let moves: Vec<_> = args
                .iter()
                .zip(regs)
                .map(|(&v, dst)| (dst, self.loc(v)))
                .collect();
            self.parallel_copy(&moves);
        }
    };
}
pub(crate) use copy_abi_results;

pub(crate) fn switch_offsets<'a>(
    out: &mut impl Sink,
    base: &str,
    labels: impl IntoIterator<Item = &'a str>,
) {
    for label in labels {
        out.integer(4, Expression::difference(label, base));
    }
}

/// The case values of a `switch`, as unsigned bits of the switch type.
pub(crate) struct SwitchPlan {
    pub values: Vec<u64>,
    pub min: u64,
    pub span: u64,
}

impl SwitchPlan {
    /// `mask` keeps the bits of the switch type.
    pub(crate) fn new(cases: &[i64], mask: u64) -> Self {
        let values: Vec<u64> = cases.iter().map(|&c| c as u64 & mask).collect();
        let (min, max) = match (values.iter().min(), values.iter().max()) {
            (Some(&min), Some(&max)) => (min, max),
            _ => (0, 0),
        };
        Self {
            values,
            min,
            span: max - min,
        }
    }

    /// Whether the cases are dense enough for a jump table indexed by
    /// `value - min`, where any index above `span` takes the default.
    pub(crate) fn jump_table(&self) -> bool {
        self.values.len() >= 4 && self.span < 3 * self.values.len() as u64 && self.span < 4096
    }

    /// Fill uncovered inputs with default entries to omit the bounds check.
    /// Large speed-oriented tables can add up to 64 entries and at most
    /// double in size while keeping the table dense.
    pub(crate) fn bound(&mut self, (lower, upper): (u64, u64), allow_large_padding: bool) -> bool {
        if !self.jump_table() {
            return false;
        }
        let min = self.min.min(lower);
        let max = (self.min + self.span).max(upper);
        let span = max - min;
        if allow_large_padding && span >= 3 * self.values.len() as u64 {
            return false;
        }
        let padding_limit = if allow_large_padding && self.values.len() >= 32 {
            (self.span + 1).min(64)
        } else {
            2
        };
        if span >= 4096 || span - self.span > padding_limit {
            return false;
        }
        self.min = min;
        self.span = span;
        true
    }

    /// The destination of each table entry from `min` to `min + span`, as an
    /// index into the switch destinations, where 0 is the default.
    pub(crate) fn table(&self) -> impl Iterator<Item = usize> + '_ {
        (0..=self.span).map(|k| {
            self.values
                .iter()
                .position(|&v| v == self.min + k)
                .map_or(0, |i| i + 1)
        })
    }

    pub(crate) fn table_labels<'a>(
        &'a self,
        targets: &'a [SwitchTarget],
    ) -> impl Iterator<Item = &'a str> + 'a {
        self.table().map(|i| targets[i].label.as_str())
    }
}

/// Assign one byte index per distinct switch target. Labels include any
/// separate landing pads needed for edge copies.
pub(crate) fn index_switch_targets<'a>(
    labels: impl Iterator<Item = &'a str>,
) -> Option<(Vec<&'a str>, Vec<u8>)> {
    let mut targets = Vec::new();
    let mut indices = Vec::new();
    let mut seen = FxHashMap::default();
    for label in labels {
        let index = *seen.entry(label).or_insert_with(|| {
            targets.push(label);
            targets.len() - 1
        });
        indices.push(u8::try_from(index).ok()?);
    }
    Some((targets, indices))
}

/// Whether a location copy from `src` to `dst` is one register-to-register
/// instruction. The backends count these for the codegen report.
pub(crate) fn is_register_move(dst: Loc, src: Loc) -> bool {
    dst != src
        && matches!(
            (dst, src),
            (Loc::Reg(_) | Loc::FReg(_), Loc::Reg(_) | Loc::FReg(_))
        )
}

/// A SIMD copy temporary must preserve every lane of these moves.
pub(crate) fn moves_use_simd<W>(moves: &[Transfer], spills: &FxHashMap<u32, W>) -> bool {
    moves
        .iter()
        .flat_map(|&(dst, src)| [dst, src])
        .any(|loc| match loc {
            Loc::FReg(_) => true,
            Loc::Stack(slot) => spills.contains_key(&slot),
            _ => false,
        })
}

/// Instructions that clobber the caller-saved registers on every target:
/// calls, the memory intrinsics, which call libc, and trapping `i128`
/// arithmetic, which calls compiler-rt.
pub(crate) fn is_call(func: &Function, data: &InstData) -> bool {
    match data {
        InstData::Call { .. } | InstData::CallIndirect { .. } | InstData::Invoke { .. } => true,
        InstData::Binary { op, args } => {
            op.can_trap() && func.value_type(func.resolve(args[0])) == Type::I128
        }
        InstData::Intrinsic { id, .. } => matches!(
            id,
            Intrinsic::Memcpy | Intrinsic::Memmove | Intrinsic::Memset | Intrinsic::Memcmp
        ),
        _ => false,
    }
}

/// Calls that may return a second time, from a `longjmp`. An `invoke` is a
/// call whose unwind edge does not change how its normal return behaves.
pub(crate) fn returns_twice(func: &Function, data: &InstData) -> bool {
    match data {
        InstData::Call { func: callee, .. } | InstData::Invoke { func: callee, .. } => {
            func.callee(*callee).sig.returns_twice
        }
        InstData::CallIndirect { sig, .. } => func.signature(*sig).returns_twice,
        _ => false,
    }
}

/// The callee of a function whose whole body is one `return_call` passing
/// its parameters unchanged. An explicit tail terminator already permits
/// discarding this activation, and every physical argument (including stack
/// arguments and aggregate pieces) is already where the callee expects it,
/// so the function can be a single jump. Callers keep the normal path for
/// debug homes.
pub(crate) fn identity_tail_callee(func: &Function) -> Option<&str> {
    let mut blocks = func.blocks();
    let entry = blocks.next()?;
    if blocks.next().is_some() {
        return None;
    }
    identity_tail_block(func, entry)
}

/// A single tail call that can use the incoming argument packet unchanged.
pub(crate) fn identity_tail_block(func: &Function, block: keel_ir::Block) -> Option<&str> {
    if func.sig.variadic || func.sig.returns_twice || func.personality.is_some() {
        return None;
    }
    let entry = func.entry_block()?;
    let [inst] = func.block_insts(block) else {
        return None;
    };
    let InstData::ReturnCall { func: callee, args } = func.inst_data(*inst) else {
        return None;
    };
    let decl = func.callee(*callee);
    (same_placement(&decl.sig, &func.sig)
        && !args.has_explicit_abi()
        && args.len() == func.block_params(entry).len()
        && args
            .iter()
            .zip(func.block_params(entry))
            .all(|(&arg, &param)| func.resolve(arg) == func.resolve(param)))
    .then_some(decl.name.as_str())
}

/// Whether arguments placed for `caller` are already placed for `callee`.
/// Equal signatures are. So are fast and C signatures of scalars and
/// pointers, which both conventions place alike, provided the callee needs
/// no extension the caller's own callers did not apply.
fn same_placement(callee: &keel_ir::Signature, caller: &keel_ir::Signature) -> bool {
    use keel_ir::{ArgExt, Purpose};
    let scalar = |p: &keel_ir::AbiParam| {
        p.purpose == Purpose::Normal
            && matches!(
                p.ty,
                Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::F32 | Type::F64 | Type::Ptr
            )
    };
    callee == caller
        || (callee.returns == caller.returns
            && !callee.variadic
            && !callee.returns_twice
            && callee.x86_vector_abi.is_none()
            && caller.x86_vector_abi.is_none()
            && callee.params.len() == caller.params.len()
            && callee.returns.iter().all(scalar)
            && callee.params.iter().zip(&caller.params).all(|(c, p)| {
                scalar(c) && c.ty == p.ty && (c.ext == ArgExt::None || c.ext == p.ext)
            }))
}

/// The literal count of an `i128` shift. Its low seven bits count.
pub(crate) fn wide_shift_count(func: &Function, data: &InstData) -> Option<(Value, u8)> {
    let InstData::Binary {
        op: BinaryOp::Shl | BinaryOp::Ushr | BinaryOp::Sshr,
        args,
    } = *data
    else {
        return None;
    };
    wide_count(func, args)
}

/// The literal count of an `i128` shift or rotation with operands `args`.
pub(crate) fn wide_count(func: &Function, args: [Value; 2]) -> Option<(Value, u8)> {
    let ValueDef::Result(count, 0) = func.value_def(func.resolve(args[1])) else {
        return None;
    };
    match *func.inst_data(count) {
        InstData::Iconst { imm, .. } if func.value_type(func.resolve(args[0])) == Type::I128 => {
            Some((args[1], (imm & 127) as u8))
        }
        _ => None,
    }
}

/// Whether the high half of the `i128` `value` is known to be zero.
pub(crate) fn zero_high_half(func: &Function, value: Value) -> bool {
    let ValueDef::Result(inst, 0) = func.value_def(func.resolve(value)) else {
        return false;
    };
    match *func.inst_data(inst) {
        InstData::Iconst { imm, .. } => imm >= 0,
        InstData::Convert { op, .. } => op == ConvertOp::Uext,
        _ => false,
    }
}

/// The largest by-value struct copied without a loop. A loop is seven
/// instructions, and a step of eight bytes is two.
pub(crate) fn inline_copy_limit(size_optimized: bool) -> u64 {
    if size_optimized { 48 } else { 128 }
}

/// A low-half subtraction feeding the high half provides less-than and
/// greater-or-equal. Reverse operands for the other ordered conditions.
pub(crate) fn wide_compare(cond: IntCC) -> (IntCC, bool) {
    match cond {
        IntCC::Sgt => (IntCC::Slt, true),
        IntCC::Sle => (IntCC::Sge, true),
        IntCC::Ugt => (IntCC::Ult, true),
        IntCC::Ule => (IntCC::Uge, true),
        _ => (cond, false),
    }
}

pub(crate) fn wide_division_symbol(op: BinaryOp) -> &'static str {
    match op {
        BinaryOp::Udiv => "__udivti3",
        BinaryOp::Sdiv => "__divti3",
        BinaryOp::Urem => "__umodti3",
        BinaryOp::Srem => "__modti3",
        _ => unreachable!("not an integer division or remainder"),
    }
}

/// Whether `data` is an atomic access of an `i128`.
pub(crate) fn wide_atomic(func: &keel_ir::Function, data: &keel_ir::InstData) -> bool {
    use keel_ir::InstData;
    let ty = match *data {
        InstData::AtomicLoad { ty, .. } => ty,
        InstData::AtomicStore { value, .. } => func.value_type(value),
        InstData::AtomicRmw { args, .. } => func.value_type(args[1]),
        InstData::AtomicCas { args, .. } => func.value_type(args[1]),
        _ => return false,
    };
    ty == keel_ir::Type::I128
}

/// One class of result register: general-purpose or floating-point.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) enum ResultClass {
    Int,
    Float,
}

pub(crate) fn result_registers(
    sig: &Signature,
    classes: Vec<ResultClass>,
    integer_bank: &[u8],
) -> Result<Vec<Loc>, String> {
    let mut integers = integer_bank.iter().copied().map(Loc::Reg);
    let mut floats = (0..8).map(Loc::FReg);
    classes
        .into_iter()
        .map(|class| {
            match class {
                ResultClass::Int => integers.next(),
                ResultClass::Float => floats.next(),
            }
            .ok_or_else(|| {
                format!(
                    "{sig}: cc(fast) returns at most {} integer and 8 float results",
                    integer_bank.len()
                )
            })
        })
        .collect()
}

/// The register class of each result of `sig`, which has more than one.
/// Version 1 returns only integers up to 64 bits, pointers, `f32` and
/// `f64`, with no extension: a struct's fields are not extended.
pub(crate) fn multi_result_classes(sig: &keel_ir::Signature) -> Result<Vec<ResultClass>, String> {
    sig.returns
        .iter()
        .map(|r| {
            if r.ext != keel_ir::ArgExt::None {
                return Err(format!(
                    "{sig}: a function with several results does not extend them"
                ));
            }
            match r.ty {
                Type::I8 | Type::I16 | Type::I32 | Type::I64 | Type::Ptr => Ok(ResultClass::Int),
                Type::F32 | Type::F64 => Ok(ResultClass::Float),
                ty => Err(format!(
                    "{sig}: a function with several results cannot return {ty} yet"
                )),
            }
        })
        .collect()
}

/// Which 8-byte unit of a C struct of the results, in order and natural
/// layout, holds each result. `None` when the struct is over 16 bytes,
/// which C returns through memory, or when two results share a unit, which
/// C would pack into one register.
pub(crate) fn result_units(returns: &[keel_ir::AbiParam]) -> Option<Vec<u64>> {
    let layout = keel_ir::Layout::Struct(
        returns
            .iter()
            .map(|r| keel_ir::Layout::Scalar(r.ty))
            .collect(),
    );
    if layout.size() > 16 {
        return None;
    }
    let units: Vec<u64> = layout
        .leaves()
        .iter()
        .map(|&(offset, _)| offset / 8)
        .collect();
    units.windows(2).all(|w| w[0] < w[1]).then_some(units)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn function(source: &str) -> Function {
        keel_ir::parse(source)
            .expect("test IR parses")
            .functions
            .remove(0)
    }

    fn call_data(func: &Function) -> Vec<&InstData> {
        func.layout_insts()
            .map(|(_, inst)| func.inst_data(inst))
            .filter(|data| is_call(func, data))
            .collect()
    }

    #[test]
    fn invoke_of_a_returns_twice_callee_returns_twice() {
        let func = function(
            "decl @setjmp(ptr) -> i32 cc(c) returns_twice\n\
             decl @plain(ptr) -> i32 cc(c)\n\
             decl @personality()\n\
             func @f(ptr) -> i32 cc(c) personality @personality {\n\
             block0(v0: ptr):\n\
             \x20   v1 = invoke @setjmp(v0), block1, block2\n\
             block1:\n\
             \x20   v2 = invoke @plain(v0), block3, block2\n\
             block3:\n\
             \x20   v3 = call @setjmp(v0)\n\
             \x20   v4 = call @plain(v0)\n\
             \x20   return v1\n\
             block2:\n\
             \x20   v5, v6 = landingpad cleanup\n\
             \x20   return v5\n\
             }\n",
        );
        let calls = call_data(&func);
        assert_eq!(calls.len(), 4);
        let twice: Vec<bool> = calls.iter().map(|d| returns_twice(&func, d)).collect();
        assert_eq!(twice, [true, false, true, false]);
        assert!(matches!(calls[0], InstData::Invoke { .. }));
    }

    #[test]
    fn switch_plan_uses_a_table_only_for_dense_cases() {
        let plan = SwitchPlan::new(&[3, 1, 2, 5], 0xff);
        assert!(plan.jump_table());
        assert_eq!((plan.min, plan.span), (1, 4));
        assert_eq!(plan.table().collect::<Vec<_>>(), [2, 3, 1, 0, 4]);
        assert!(!SwitchPlan::new(&[1, 2, 3], 0xff).jump_table());
        assert!(!SwitchPlan::new(&[0, 10, 20, 30], 0xff).jump_table());
        // Masked to the switch type: -1 is 0xff for an i8 switch.
        assert_eq!(SwitchPlan::new(&[-1], 0xff).values, [0xff]);
    }
}
