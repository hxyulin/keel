//! Clone a scalar no-op guard while retaining the original slow call.
use crate::ir_match::{at_most, small_clone_source};
use crate::{InlineBudget, InlineSite, ir_match::guard_integer};
use keel_ir::dominators::ControlFlowGraph;
use keel_ir::fxhash::FxHashMap;
use keel_ir::{
    BinaryOp, BlockCall, Function, FunctionAttrs, InsertPoint, Inst, InstData, Module, Purpose,
    Signature, Value, ValueDef,
};

const MAX_GUARD_INSTS: usize = 8;
pub(super) const MAX_MODULE_GROWTH: usize = 4096;
pub(super) const MAX_CALLER_GROWTH: usize = 1024;
const MAX_MODULE_SITES: usize = 256;

pub(crate) static INLINE_GUARDS: crate::ModulePass = crate::ModulePass::scoped(
    "inline-guards",
    "inline scalar guards that prove a void call does nothing",
    |module, context| {
        run(
            module,
            context.enabled,
            context.budget,
            context.sites.as_deref_mut(),
            context.changed,
        );
        Some(context.changed.contains(&true))
    },
)
.with_family(crate::PassFamily::Inline)
.with_inline_budget();

pub(super) struct Guard {
    signature: Signature,
    attrs: FunctionAttrs,
    parameters: Vec<Value>,
    code: Vec<(Value, InstData)>,
    condition: Value,
    execute_when_true: bool,
}

pub(super) fn summarize(f: &Function) -> Option<Guard> {
    if super::eligibility::eligibility_reason(f, true).is_some()
        || f.personality.is_some()
        || f.attrs.alwaysinline
        || f.attrs.cold
        || f.attrs.noreturn
        || !f.sig.returns.is_empty()
        || f.sig.params.len() > 32
        || f.sig.params.iter().any(|p| p.purpose != Purpose::Normal)
        || !small_clone_source(f)
        || !at_most(f.blocks(), 32)
        || f.debug_loc.is_some()
        || !f.debug_vars.is_empty()
        || f.first_inst_loc().is_some()
    {
        return None;
    }
    let entry = f.entry_block()?;
    let (&term, prefix) = f.block_insts(entry).split_last()?;
    let InstData::Brif { cond, dests } = f.inst_data(term) else {
        return None;
    };
    let empty = |b| {
        f.block_params(b).is_empty()
            && matches!(f.block_insts(b), [i] if matches!(f.inst_data(*i), InstData::Return { args } if args.is_empty()))
    };
    if !dests.iter().all(|d| d.args.is_empty()) || empty(dests[0].block) == empty(dests[1].block) {
        return None;
    }
    // Entry stores may initialize private aggregate transport homes. Prove the
    // entire prefix unobservable on the empty edge, not just the guard's slice.
    // External reads, volatile accesses, calls and escaping addresses decline.
    let mut addresses = FxHashMap::default();
    for &i in prefix {
        match f.inst_data(i) {
            InstData::StackAddr { slot } => {
                let result = f.first_result(i);
                if f.resolve(result) == result {
                    addresses.insert(result, (*slot, 0u64));
                }
            }
            InstData::Binary {
                op: BinaryOp::Ptradd,
                args,
            } => {
                if let Some(&(slot, off)) = addresses.get(&f.resolve(args[0])) {
                    let delta = crate::ir_match::int_const(f, args[1])?;
                    let off = off.checked_add(u64::try_from(delta).ok()?)?;
                    let result = f.first_result(i);
                    if f.resolve(result) == result {
                        addresses.insert(result, (slot, off));
                    }
                }
            }
            InstData::Store { addr, value, flags } if !flags.volatile => {
                let &(slot, off) = addresses.get(&f.resolve(*addr))?;
                let slot_data = f.stack_slot(slot);
                let end = off.checked_add(u64::from(f.value_type(*value).bytes()?))?;
                if end > u64::from(slot_data.size)
                    || flags.align > slot_data.align
                    || !off.is_multiple_of(u64::from(flags.align))
                {
                    return None;
                }
            }
            data if guard_integer(data) => {}
            _ => return None,
        }
    }
    let parameters = f.block_params(entry).to_vec();
    let mut code = Vec::new();
    fn collect(
        f: &Function,
        parameters: &[Value],
        value: Value,
        code: &mut Vec<(Value, InstData)>,
        fuel: &mut usize,
    ) -> Option<()> {
        let value = f.resolve(value);
        if parameters.contains(&value) || code.iter().any(|(v, _)| *v == value) {
            return Some(());
        }
        *fuel = fuel.checked_sub(1)?;
        let ValueDef::Result(i, 0) = f.value_def(value) else {
            return None;
        };
        let data = f.inst_data(i);
        if Some(f.inst_block(i)) != f.entry_block() || !guard_integer(data) {
            return None;
        }
        let mut operands = Vec::new();
        data.for_each_operand(|v| operands.push(v));
        for operand in operands {
            collect(f, parameters, operand, code, fuel)?;
        }
        let mut data = data.clone();
        data.for_each_operand_mut(|v| *v = f.resolve(*v));
        code.push((value, data));
        Some(())
    }
    let mut fuel = MAX_GUARD_INSTS;
    collect(f, &parameters, *cond, &mut code, &mut fuel)?;
    Some(Guard {
        signature: f.sig.clone(),
        attrs: f.attrs.clone(),
        parameters,
        code,
        condition: f.resolve(*cond),
        execute_when_true: empty(dests[1].block),
    })
}

impl Guard {
    pub(super) fn growth(&self) -> usize {
        self.code.len() + 2
    }

    fn compatible(&self, caller: &Function, decl: &keel_ir::FuncDecl) -> bool {
        decl.sig == self.signature
            && !decl.attrs.noinline
            && !decl.attrs.optnone
            && !decl.attrs.noreturn
            && caller.attrs.fast_math == self.attrs.fast_math
            && caller.attrs.x86_no_sse == self.attrs.x86_no_sse
            && caller.attrs.x86_no_x87 == self.attrs.x86_no_x87
            && caller
                .attrs
                .target_features
                .permits_inlining(&self.attrs.target_features)
    }

    fn matches(&self, f: &Function, value: Value, expected: Value, arguments: &[Value]) -> bool {
        let value = f.resolve(value);
        if let Some(index) = self.parameters.iter().position(|&p| p == expected) {
            return value == f.resolve(arguments[index]);
        }
        let Some((_, expected_data)) = self.code.iter().find(|(v, _)| *v == expected) else {
            return false;
        };
        let ValueDef::Result(i, 0) = f.value_def(value) else {
            return false;
        };
        let actual = f.inst_data(i);
        let mut operands = Vec::new();
        actual.for_each_operand(|v| operands.push(v));
        let mut mapped = expected_data.clone();
        let mut index = 0;
        let mut equal = true;
        mapped.for_each_operand_mut(|v| {
            if let Some(&actual) = operands.get(index) {
                equal &= self.matches(f, actual, *v, arguments);
                *v = actual;
            } else {
                equal = false;
            }
            index += 1;
        });
        equal && mapped == *actual
    }

    pub(super) fn apply(&self, f: &mut Function, call: Inst, arguments: &[Value]) {
        let mut values: FxHashMap<_, _> = self
            .parameters
            .iter()
            .copied()
            .zip(arguments.iter().map(|&v| f.resolve(v)))
            .collect();
        for (value, data) in &self.code {
            let mut data = data.clone();
            data.for_each_operand_mut(|v| *v = values[v]);
            let i = f.insert_inst(InsertPoint::Before(call), data);
            f.set_inst_loc(i, f.inst_loc(call));
            values.insert(*value, f.first_result(i));
        }
        let block = f.inst_block(call);
        let position = f.inst_index(call);
        let continuation = f.create_block();
        f.move_insts_to_end(block, position + 1, continuation);
        let slow = f.create_block();
        f.move_insts_to_end(block, position, slow);
        let destinations = [slow, continuation];
        let dests = Box::new(std::array::from_fn(|i| BlockCall {
            cold: false,
            block: destinations[i ^ usize::from(!self.execute_when_true)],
            args: Vec::new(),
        }));
        f.insert_inst(
            InsertPoint::End(block),
            InstData::Brif {
                cond: values[&self.condition],
                dests,
            },
        );
        f.insert_inst(
            InsertPoint::End(slow),
            InstData::Jump {
                dest: BlockCall {
                    cold: false,
                    block: continuation,
                    args: Vec::new(),
                },
            },
        );
    }
}

fn supports_guards(f: &Function) -> bool {
    !f.sig.returns_twice
        && f.personality.is_none()
        && !f.attrs.naked
        && !f.attrs.interrupt
        && f.debug_loc.is_none()
        && f.debug_vars.is_empty()
}

/// Return the arguments only when cloning the guard at this site is legal.
pub(super) fn reserve_arguments(f: &Function, guard: &Guard, call: Inst) -> Option<Vec<Value>> {
    let InstData::Call { func, args } = f.inst_data(call) else {
        return None;
    };
    (supports_guards(f) && !args.has_explicit_abi() && guard.compatible(f, f.callee(*func)))
        .then(|| args.to_vec())
}

fn run(
    module: &mut Module,
    enabled: &dyn Fn(&Function) -> bool,
    budget: &mut InlineBudget,
    mut sites: Option<&mut Vec<InlineSite>>,
    changed: &mut Vec<bool>,
) {
    changed.resize(module.functions.len(), false);
    let summaries: FxHashMap<_, _> = module
        .functions
        .iter()
        .filter_map(|f| summarize(f).map(|guard| (f.name.clone(), guard)))
        .collect();
    if summaries.is_empty() {
        return;
    }
    let mut growth = 0;
    let mut count = 0;
    for (f, changed) in module.functions.iter_mut().zip(changed) {
        if !enabled(f) || !supports_guards(f) {
            continue;
        }
        if !f.layout_insts().any(|(_, i)| {
            matches!(f.inst_data(i), InstData::Call { func, .. } if summaries.contains_key(&f.callee(*func).name))
        }) {
            continue;
        }
        let cfg = ControlFlowGraph::compute(f);
        let calls: Vec<_> = f
            .layout_insts()
            .filter_map(|(block, call)| {
                let InstData::Call { func, args } = f.inst_data(call) else {
                    return None;
                };
                let decl = f.callee(*func);
                let guard = summaries.get(&decl.name)?;
                if args.has_explicit_abi() || !guard.compatible(f, decl) {
                    return None;
                }
                // A repeated invocation must not wrap the retained slow call again.
                if let [pred] = cfg.preds(block)
                    && let Some(&term) = f.block_insts(*pred).last()
                    && let InstData::Brif { cond, dests } = f.inst_data(term)
                    && dests[0].block != dests[1].block
                    && dests[usize::from(!guard.execute_when_true)].block == block
                    && guard.matches(f, *cond, guard.condition, args)
                {
                    return None;
                }
                Some((call, guard, args.to_vec(), decl.name.clone()))
            })
            .collect();
        let mut caller_growth = 0;
        for (call, guard, arguments, name) in calls {
            let added = guard.growth();
            if count == MAX_MODULE_SITES
                || growth + added > MAX_MODULE_GROWTH
                || caller_growth + added > MAX_CALLER_GROWTH
                || budget.used + added > budget.limit
            {
                continue;
            }
            guard.apply(f, call, &arguments);
            *changed = true;
            if let Some(sites) = sites.as_deref_mut() {
                sites.push(InlineSite::new(
                    f,
                    &name,
                    call,
                    false,
                    "guard_prefix_inlined",
                ));
            }
            caller_growth += added;
            growth += added;
            budget.used += added;
            count += 1;
        }
    }
}
