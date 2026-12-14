//! Bounded constant-argument templates for otherwise unprofitable Full sites.
use super::InlineLimits;
use super::cost::{CALL_SITE_COST, acyclic_cfg, inline_cost, profitability_reason};
use crate::ir_match::{at_most, small_clone_source};
use keel_ir::fxhash::FxHashMap;
use keel_ir::{Function, InsertPoint, Inst, InstData, Purpose, Type, ValueDef};

const MAX_ATTEMPTS: usize = 64;
const MAX_MERGED_ATTEMPTS: usize = 384;
const MAX_MERGED_RESIDUAL_COST: usize = 48;
const MAX_PER_TEMPLATE: usize = 4;

/// Bound cloning work, including dead arena entries and metadata tables.
pub(super) fn eligible(f: &Function) -> bool {
    f.num_stack_slots() <= 128
        && f.personality.is_none()
        && small_clone_source(f)
        && f.num_blocks() <= 128
        && at_most(f.blocks(), 64)
        && at_most(f.callees(), 128)
        && at_most(f.data_symbols(), 128)
        && at_most(f.signatures(), 64)
        && f.debug_scopes.len() <= 64
        && f.debug_vars.is_empty()
        && f.first_inst_loc().is_none()
        && f.sig.params.iter().all(|p| p.purpose == Purpose::Normal)
        && acyclic_cfg(f)
}

type Key = (usize, Vec<(usize, Type, i64)>);

pub(super) struct Body {
    pub function: Box<Function>,
    pub cost: (usize, u64),
}

pub(super) struct Cache {
    merged: bool,
    entries: FxHashMap<Key, Option<usize>>,
    attempts: FxHashMap<usize, usize>,
    pub bodies: Vec<Body>,
}

impl Cache {
    pub(super) fn new(merged: bool) -> Self {
        Self {
            merged,
            entries: FxHashMap::default(),
            attempts: FxHashMap::default(),
            bodies: Vec::new(),
        }
    }

    pub fn get(
        &mut self,
        index: usize,
        callee: &Function,
        caller: &Function,
        call: Inst,
    ) -> Option<usize> {
        let InstData::Call { func, args } = caller.inst_data(call) else {
            return None;
        };
        if caller.sig.returns_twice
            || caller.personality.is_some()
            || caller.attrs.fast_math != callee.attrs.fast_math
            || caller.attrs.x86_no_sse != callee.attrs.x86_no_sse
            || caller.attrs.x86_no_x87 != callee.attrs.x86_no_x87
            || caller.callee(*func).sig != callee.sig
            || !caller
                .attrs
                .target_features
                .permits_inlining(&callee.attrs.target_features)
        {
            return None;
        }
        let literals: Vec<_> = args
            .iter()
            .enumerate()
            .filter_map(|(i, &v)| {
                let ValueDef::Result(inst, 0) = caller.value_def(caller.resolve(v)) else {
                    return None;
                };
                match *caller.inst_data(inst) {
                    InstData::Iconst { ty, imm } if ty != Type::I128 => Some((i, ty, imm)),
                    _ => None,
                }
            })
            .collect();
        if literals.is_empty() {
            return None;
        }
        let key = (index, literals);
        if let Some(&result) = self.entries.get(&key) {
            return result;
        }
        let attempts = self.attempts.entry(index).or_default();
        let max_attempts = if self.merged {
            MAX_MERGED_ATTEMPTS
        } else {
            MAX_ATTEMPTS
        };
        if self.entries.len() >= max_attempts || *attempts >= MAX_PER_TEMPLATE {
            return None;
        }
        if !eligible(callee) {
            return None;
        }
        *attempts += 1;
        let mut function = crate::analysis::TrialGuard::clone_of(callee);
        let entry = function
            .entry_block()
            .expect("eligible template has an entry");
        let first = function.block_insts(entry)[0];
        crate::canonicalize::run(&mut function);
        let mut replacements = FxHashMap::default();
        for &(i, ty, imm) in &key.1 {
            let parameter = function.block_params(entry)[i];
            let literal = function.ins(InsertPoint::Before(first)).iconst(ty, imm);
            replacements.insert(parameter, literal);
        }
        // Keep entry parameter definitions intact. Aliasing one to a literal
        // would make DCE retain that literal as an ABI root after its branch
        // disappears, charging and cloning an otherwise dead instruction.
        let instructions: Vec<_> = function.layout_insts().map(|(_, i)| i).collect();
        for instruction in instructions {
            function
                .inst_data_mut(instruction)
                .for_each_operand_mut(|value| {
                    if let Some(&literal) = replacements.get(value) {
                        *value = literal;
                    }
                });
        }
        // These existing transforms preserve trap and memory order. A fixed
        // number of rounds bounds speculative work; no module or recursive pass.
        for _ in 0..2 {
            crate::canonicalize::run(&mut function);
            crate::instcombine::run(&mut function);
            crate::simplify_cfg::run(&mut function);
            crate::phi_simplify::run(&mut function);
            crate::dce::run(&mut function);
        }
        let cost = inline_cost(&function);
        // Charge the simplified clone. In a merged module a larger residue
        // can pay for the call when specialization removes most of its body.
        let threshold = if self.merged {
            MAX_MERGED_RESIDUAL_COST.min(inline_cost(callee).0 / 2)
        } else {
            CALL_SITE_COST
        };
        let result = if cost.0 <= threshold
            && profitability_reason(&function, true, false, InlineLimits::default()).is_none()
        {
            let result = self.bodies.len();
            self.bodies.push(Body {
                function: Box::new(function.into_inner()),
                cost,
            });
            Some(result)
        } else {
            None
        };
        self.entries.insert(key, result);
        result
    }
}

impl Drop for Cache {
    fn drop(&mut self) {
        // Speculative templates never belong to the module. Drop their
        // address-keyed analyses before their heap storage can be reused.
        for body in &self.bodies {
            crate::analysis::forget(&body.function);
        }
    }
}
