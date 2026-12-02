//! Shared recognition and helper construction for guarded matrix loops.
use crate::ModuleContext;
use crate::ir_match::{def, int_const};
use crate::loop_ir::{
    bin, branch_to, cmp, edge, guarded_void_call, iconst, ptr_bits, ranges_disjoint,
};
use keel_ir::fxhash::FxHashSet;
use keel_ir::{
    BinaryOp as B, Block, CallConv, DataLayout, Function, Inst, InstData, IntCC, Module, Purpose,
    Signature, Value,
};
use std::ops::RangeInclusive;

const FUNCTION_LIMIT: usize = 4;

pub(crate) fn outline<P>(
    module: &mut Module,
    context: &mut ModuleContext<'_>,
    name_prefix: &str,
    analyze: fn(&Function) -> Option<P>,
    recipe: fn(&Signature, &str, &P) -> Function,
    guard: fn(&mut Function, &Function, &P),
) -> bool {
    if context.layout != Some(DataLayout::NATIVE64)
        || !module.assembly.is_empty()
        || module.functions.iter().any(|f| {
            f.layout_insts()
                .any(|(_, i)| matches!(f.inst_data(i), InstData::InlineAsm { .. }))
        })
    {
        return false;
    }
    let plans: Vec<_> = module
        .functions
        .iter()
        .enumerate()
        .filter(|(_, f)| context.enabled(f))
        .filter_map(|(index, f)| analyze(f).map(|plan| (index, plan)))
        .take(FUNCTION_LIMIT)
        .collect();
    if plans.is_empty() {
        return false;
    }
    let mut names: FxHashSet<_> = module
        .functions
        .iter()
        .flat_map(|f| {
            std::iter::once(f.name.as_str())
                .chain(f.callees().map(|(_, d)| d.name.as_str()))
                .chain(f.data_symbols().map(|(_, name)| name))
        })
        .chain(module.decls.iter().map(|d| d.name.as_str()))
        .chain(module.data.iter().map(|d| d.name.as_str()))
        .map(str::to_owned)
        .collect();
    context.changed.resize(module.functions.len(), false);
    for (index, plan) in plans {
        let name = (0..)
            .map(|suffix| format!("{name_prefix}{index}_{suffix}"))
            .find(|name| names.insert(name.clone()))
            .expect("available matrix helper name");
        let f = &mut module.functions[index];
        let mut helper = recipe(&f.sig, &name, &plan);
        helper.attrs.optimize = f.attrs.optimize.clone();
        helper.attrs.target_features = f.attrs.target_features.clone();
        guard(f, &helper, &plan);
        context.changed[index] = true;
        module.functions.push(helper);
        context.changed.push(true);
    }
    true
}

pub(crate) fn normalize(f: &Function, arity: usize, limit: usize) -> Option<Function> {
    if f.sig.params.len() != arity
        || !f.sig.returns.is_empty()
        || f.sig.variadic
        || f.sig.returns_twice
        || f.sig.x86_vector_abi.is_some()
        || f.sig.params.iter().any(|p| p.purpose != Purpose::Normal)
        || f.attrs.optnone
        || f.attrs.naked
        || f.attrs.interrupt
        || f.stack_slots().next().is_some()
        || f.layout_insts().take(limit + 1).count() > limit
        || f.layout_insts().any(|(_, i)| f.inst_loc(i).is_some())
    {
        return None;
    }
    let mut f = f.clone();
    crate::simplify_cfg::run(&mut f);
    crate::phi_simplify::run(&mut f);
    crate::dce::run(&mut f);
    crate::canonicalize::run(&mut f);
    Some(f)
}

pub(crate) fn helper(mut sig: Signature, name: &str) -> Function {
    sig.cc = CallConv::Fast;
    let mut f = Function::new(name, sig);
    f.local = true;
    f.attrs.noinline = true;
    f
}

pub(crate) fn pair(args: [Value; 2], a: Value, b: Value) -> bool {
    args == [a, b] || args == [b, a]
}

pub(crate) fn scaled(f: &Function, value: Value, bytes: u32) -> Option<(Inst, Value)> {
    let inst = def(f, value)?;
    let InstData::Binary { op, args: [a, b] } = *f.inst_data(inst) else {
        return None;
    };
    let value = match op {
        B::Shl if int_const(f, b) == Some(i64::from(bytes.trailing_zeros())) => a,
        B::Imul if int_const(f, b) == Some(i64::from(bytes)) => a,
        B::Imul if int_const(f, a) == Some(i64::from(bytes)) => b,
        _ => return None,
    };
    Some((inst, f.resolve(value)))
}

pub(crate) struct Guard {
    pub args: Vec<Value>,
    pub alias: Block,
    slow: Block,
    fast: Block,
}

impl Guard {
    pub(crate) fn new(
        f: &mut Function,
        dimension: usize,
        bounds: RangeInclusive<i64>,
        signed: bool,
    ) -> Self {
        let entry = f.entry_block().expect("recognized matrix entry");
        let args = f.block_params(entry).to_vec();
        let [slow, alias, fast] = std::array::from_fn(|_| f.create_block());
        f.move_insts_to_end(entry, 0, slow);
        let n = args[dimension];
        let ty = f.value_type(n);
        let min = iconst(f, entry, ty, *bounds.start());
        let max = iconst(f, entry, ty, *bounds.end());
        let (at_least, at_most) = if signed {
            (IntCC::Sge, IntCC::Sle)
        } else {
            (IntCC::Uge, IntCC::Ule)
        };
        let lower = cmp(f, entry, at_least, n, min);
        let upper = cmp(f, entry, at_most, n, max);
        let valid = bin(f, entry, B::And, lower, upper);
        branch_to(f, entry, valid, edge(alias, &[]), edge(slow, &[]));
        Self {
            args,
            alias,
            slow,
            fast,
        }
    }

    /// Each range pairs a pointer argument index with a byte length. The
    /// output range comes last. Input ranges may overlap each other.
    pub(crate) fn call_if_disjoint<const N: usize>(
        self,
        f: &mut Function,
        helper: &Function,
        ranges: [(usize, Value); N],
    ) {
        let alias = self.alias;
        let bases = ranges.map(|(index, _)| ptr_bits(f, alias, self.args[index]));
        let ends: [Value; N] =
            std::array::from_fn(|i| bin(f, alias, B::Iadd, bases[i], ranges[i].1));
        let nowrap: [Value; N] =
            std::array::from_fn(|i| cmp(f, alias, IntCC::Uge, ends[i], bases[i]));
        let output = [bases[N - 1], ends[N - 1]];
        let separate: [Option<Value>; N] = std::array::from_fn(|i| {
            (i < N - 1).then(|| ranges_disjoint(f, alias, [bases[i], ends[i]], output))
        });
        let valid = nowrap
            .into_iter()
            .chain(separate.into_iter().flatten())
            .reduce(|a, b| bin(f, alias, B::And, a, b))
            .expect("matrix output range");
        guarded_void_call(f, alias, valid, self.fast, self.slow, helper, self.args);
    }
}
