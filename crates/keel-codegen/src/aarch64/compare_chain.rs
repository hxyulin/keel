//! Combine comparisons joined by AND and OR in the flags.
//!
//! `cmp` tests the first comparison. Each further one is a `ccmp`: it compares
//! if the result so far leaves the outcome open, and otherwise sets flags that
//! settle it. Every comparison of a chain has the chain as its only user.
use super::*;
use crate::cover::Cover;
use crate::select::{ChainLink, Selection};

/// Comparisons in one chain, all of which always run.
const LINKS: usize = 4;
/// How far before its root a chain looks for its comparisons.
const WINDOW: usize = 16;

struct Chain<'a> {
    func: &'a Function,
    selection: &'a Selection,
    uses: &'a [u8],
    /// What runs before the root, up to the last call.
    window: &'a [Inst],
    /// The root, and the joins and extensions below it.
    nodes: Vec<Inst>,
    links: Vec<ChainLink>,
}

/// Claims the chains of `func`, which must have no inline assembly. `uses` are
/// [`crate::fold::use_counts`] of `func`.
pub(super) fn select(func: &Function, selection: &mut Selection, uses: &[u8]) {
    for block in func.blocks() {
        let insts = func.block_insts(block);
        for (end, &root) in insts.iter().enumerate().rev() {
            if !is_join(func, root) || !selection.is_free_with_raw_operands(func, root) {
                continue;
            }
            // Past a call, the comparisons' operands would have to survive it.
            let start = end.saturating_sub(WINDOW);
            let start = insts[start..end]
                .iter()
                .rposition(|&i| is_call(func, func.inst_data(i)))
                .map_or(start, |at| start + at + 1);
            let mut chain = Chain {
                func,
                selection,
                uses,
                window: &insts[start..end],
                nodes: Vec::new(),
                links: Vec::new(),
            };
            if !chain.join(root) {
                continue;
            }
            let Chain {
                nodes, mut links, ..
            } = chain;
            // `cmp` encodes more constants than `ccmp`, and comparisons joined
            // by one operation can run in any order.
            let or = links[1].or;
            if links[1..].iter().all(|link| link.or == or)
                && let Some(at) = links
                    .iter()
                    .position(|l| literal(func, l.compare).is_some_and(|k| k.unsigned_abs() > 31))
            {
                links.swap(0, at);
                links.iter_mut().for_each(|link| link.or = or);
            }
            let mut operands = Vec::new();
            for link in &links {
                for arg in compare_args(func, link.compare).map(|v| func.resolve(v)) {
                    if crate::fold::iconst(func, arg).is_none() {
                        operands.push(arg);
                    }
                }
                selection.cover(link.compare);
            }
            nodes[1..].iter().for_each(|&node| selection.cover(node));
            selection.claim(Cover::Aarch64CompareChain, root);
            selection.set_operands(root, operands);
            selection.compare_chains.insert(root, links);
        }
    }
}

impl Chain<'_> {
    /// Appends the comparisons below `join` in evaluation order.
    fn join(&mut self, join: Inst) -> bool {
        let InstData::Binary { op, args } = *self.func.inst_data(join) else {
            return false;
        };
        self.nodes.push(join);
        let (Some(a), Some(b)) = (self.child(args[0]), self.child(args[1])) else {
            return false;
        };
        // One side may be a chain already. The other joins its result.
        let (first, second) = if is_join(self.func, b) {
            (b, a)
        } else {
            (a, b)
        };
        if !is_compare(self.func, second) {
            return false;
        }
        if is_compare(self.func, first) {
            self.links.push(ChainLink {
                compare: first,
                or: false,
            });
        } else if !self.join(first) {
            return false;
        }
        self.links.push(ChainLink {
            compare: second,
            or: op == BinaryOp::Or,
        });
        self.links.len() <= LINKS
    }

    /// The comparison or join that gives `value`, if only the chain needs it.
    fn child(&mut self, value: Value) -> Option<Inst> {
        let value = self.func.resolve(value);
        let ValueDef::Result(inst, 0) = self.func.value_def(value) else {
            return None;
        };
        let location = |inst| self.func.inst_loc(inst).map(|l| (l.file, l.line));
        (self.uses[value.index()] == 1
            && self.window.contains(&inst)
            && self.selection.is_free(inst)
            && location(inst) == location(self.nodes[0]))
        .then_some(())?;
        // Widening keeps 0 and 1.
        if let InstData::Convert {
            op: ConvertOp::Uext,
            arg,
            ..
        } = *self.func.inst_data(inst)
        {
            self.nodes.push(inst);
            return self.child(arg);
        }
        Some(inst)
    }
}

fn is_join(func: &Function, inst: Inst) -> bool {
    matches!(
        func.inst_data(inst),
        InstData::Binary {
            op: BinaryOp::And | BinaryOp::Or,
            ..
        }
    ) && matches!(
        func.value_type(func.first_result(inst)),
        Type::I8 | Type::I16 | Type::I32 | Type::I64
    )
}

/// A comparison of registers, or of one with a constant.
fn is_compare(func: &Function, inst: Inst) -> bool {
    match *func.inst_data(inst) {
        InstData::Icmp { args, .. } => {
            func.value_type(func.resolve(args[0])) != Type::I128
                && crate::fold::iconst(func, args[0]).is_none()
        }
        InstData::Fcmp { .. } => true,
        _ => false,
    }
}

fn compare_args(func: &Function, compare: Inst) -> [Value; 2] {
    match *func.inst_data(compare) {
        InstData::Icmp { args, .. } | InstData::Fcmp { args, .. } => args,
        _ => unreachable!("a chain holds comparisons"),
    }
}

fn is_signed(cond: IntCC) -> bool {
    matches!(cond, IntCC::Slt | IntCC::Sle | IntCC::Sgt | IntCC::Sge)
}

/// The constant that an integer comparison tests against, as its operands are
/// extended: narrow ones are compared as 32 bits.
fn literal(func: &Function, compare: Inst) -> Option<i64> {
    let InstData::Icmp { cond, args } = *func.inst_data(compare) else {
        return None;
    };
    let k = crate::fold::iconst(func, args[1])?;
    Some(match func.value_type(func.resolve(args[0])) {
        Type::I8 if !is_signed(cond) => i64::from(k as u8),
        Type::I16 if !is_signed(cond) => i64::from(k as u16),
        _ => k,
    })
}

/// Flags that make the condition `code` hold.
fn flags(code: &str) -> u32 {
    let [n, z, c, v] = [8, 4, 2, 1];
    match code {
        "eq" | "le" | "ls" => z,
        "hs" | "hi" => c,
        "lt" | "mi" => n,
        "vs" => v,
        "ne" | "gt" | "ge" | "lo" | "pl" | "vc" => 0,
        _ => unreachable!("condition `{code}`"),
    }
}

impl FunctionCompiler<'_> {
    /// Sets the flags to the result of a chain, and returns its condition.
    pub(super) fn compare_chain(&mut self, links: &[ChainLink]) -> &'static str {
        let mut result = None;
        for link in links {
            // The comparison runs if the result so far is `run`.
            let run = result.map(|code| if link.or { invert_cond(code) } else { code });
            result = Some(self.chain_link(link, run));
        }
        result.expect("a chain of comparisons")
    }

    fn chain_link(&mut self, link: &ChainLink, run: Option<&'static str>) -> &'static str {
        let settled = |code: &'static str| flags(if link.or { code } else { invert_cond(code) });
        match *self.func.inst_data(link.compare) {
            InstData::Icmp { cond, args } => {
                let ty = self.ty(args[0]);
                let code = cond_code(cond);
                let a = self.use_reg(args[0], S0);
                let a = if !is_signed(cond) && self.zero_extended_narrow(args[0]) {
                    a
                } else {
                    self.extend(S0, a, ty, is_signed(cond))
                };
                let left = reg(a, ty);
                let (negative, right) = match literal(self.func, link.compare) {
                    // Subtracting a negative constant sets the flags of adding
                    // its magnitude.
                    Some(k) if k.unsigned_abs() < if run.is_some() { 32 } else { 4096 } => {
                        (k < 0, Arg::imm(k.unsigned_abs()))
                    }
                    Some(k) => {
                        self.materialize(S1, k as u64, !fits_w(ty));
                        (false, reg(S1, ty).into())
                    }
                    None => {
                        let b = self.use_reg(args[1], S1);
                        let b = if !is_signed(cond) && self.zero_extended_narrow(args[1]) {
                            b
                        } else {
                            self.extend(S1, b, ty, is_signed(cond))
                        };
                        (false, reg(b, ty).into())
                    }
                };
                match run {
                    Some(run) => self.mach(
                        if negative { "ccmn" } else { "ccmp" },
                        [left.into(), right, Arg::imm(settled(code)), run.into()],
                    ),
                    None => {
                        self.mach(if negative { "cmn" } else { "cmp" }, [left.into(), right]);
                    }
                }
                code
            }
            InstData::Fcmp { cond, args } => {
                let ty = self.ty(args[0]);
                let code = float_cond_code(cond);
                let a = freg(self.use_freg(args[0], FS0), ty);
                let b = freg(self.use_freg(args[1], FS1), ty);
                match run {
                    Some(run) => self.mach(
                        "fccmp",
                        [a.into(), b.into(), Arg::imm(settled(code)), run.into()],
                    ),
                    None => self.mach("fcmp", [a.into(), b.into()]),
                }
                code
            }
            _ => unreachable!("a chain holds comparisons"),
        }
    }
}
