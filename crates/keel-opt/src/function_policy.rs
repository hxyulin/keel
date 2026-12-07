//! Ordered function-local schedules with guarded module passes.
use crate::{
    ModuleContext, OptError, OptimizationContext, OptimizationReport, OptimizationTier, Pass,
    PassFamily, Trace,
};
use keel_ir::{Function, FunctionOptLevel, FunctionPolicy, Module};

/// Preserve pass behavior and ordering while limiting its mutation scope.
struct ScopedPass<'a> {
    pass: &'a dyn Pass,
    functions: keel_ir::fxhash::FxHashSet<String>,
}
impl Pass for ScopedPass<'_> {
    fn name(&self) -> &'static str {
        self.pass.name()
    }
    fn description(&self) -> &'static str {
        self.pass.description()
    }
    fn enabled_for(&self, function: &Function) -> bool {
        self.functions.contains(&function.name) && self.pass.enabled_for(function)
    }
    fn run(&self, function: &mut Function, context: &OptimizationContext) -> bool {
        self.pass.run(function, context)
    }
    // The manager builds `context` from `enabled_for` above.
    fn run_module(&self, module: &mut Module, context: &mut ModuleContext<'_>) -> Option<bool> {
        self.pass.run_module(module, context)
    }
    fn cleanup_passes(&self) -> &'static [&'static dyn Pass] {
        self.pass.cleanup_passes()
    }
    fn arranges_values(&self) -> bool {
        self.pass.arranges_values()
    }
    fn deterministic(&self) -> bool {
        self.pass.deterministic()
    }
    fn requires_canonical_form(&self) -> bool {
        self.pass.requires_canonical_form()
    }
    fn produces_canonical_form(&self) -> bool {
        self.pass.produces_canonical_form()
    }
    fn uses_inline_budget(&self) -> bool {
        self.pass.uses_inline_budget()
    }
    fn family(&self) -> PassFamily {
        self.pass.family()
    }
}

fn tier(level: FunctionOptLevel) -> OptimizationTier {
    match level {
        FunctionOptLevel::None => OptimizationTier::None,
        FunctionOptLevel::Fast => OptimizationTier::Fast,
        FunctionOptLevel::Balanced => OptimizationTier::Balanced,
        FunctionOptLevel::Full => OptimizationTier::Full,
        FunctionOptLevel::Size => OptimizationTier::Size,
        _ => OptimizationTier::None,
    }
}

/// The same registered pass. Compares the vtable too: zero-sized passes
/// may share an address.
fn same(a: &dyn Pass, b: &dyn Pass) -> bool {
    std::ptr::eq(a, b)
}

/// A pass and its distance from the end of the preset it comes from.
type Step<'a> = (usize, &'a dyn Pass);

fn selected<'a>(function: &Function, defaults: &[&'a dyn Pass]) -> Result<Vec<Step<'a>>, OptError> {
    let policy =
        FunctionPolicy::resolve(&function.attrs).map_err(|message| OptError::FunctionPolicy {
            func: function.name.clone(),
            message,
        })?;
    let level = policy.level;
    let planned: Vec<&'a dyn Pass> = match level {
        Some(level) => tier(level)
            .pipeline()
            .iter()
            .map(|name| crate::find_pass(name).expect("registered preset pass"))
            .collect(),
        None => defaults.to_vec(),
    };
    let length = planned.len();
    let mut passes: Vec<Step<'a>> = (1..=length)
        .rev()
        .zip(planned)
        .filter(|(_, pass)| {
            let setting = match pass.family() {
                PassFamily::Other => None,
                PassFamily::Inline => policy.inline,
                PassFamily::Unroll => policy.unroll,
                PassFamily::Vectorize => policy.vectorize,
            };
            setting != Some(false)
        })
        .collect();
    if !policy.disabled() {
        for (enabled, pass) in [
            (policy.inline, crate::INLINE_NONINTERPOSABLE),
            (policy.unroll, crate::LOOP_UNROLL),
            (policy.vectorize, crate::LOOP_VECTORIZE),
        ] {
            if enabled == Some(true) && !passes.iter().any(|&(_, planned)| same(planned, pass)) {
                passes.push((0, pass));
            }
        }
    }
    if function.attrs.flatten && !policy.disabled() && policy.inline != Some(false) {
        passes.retain(|(_, pass)| pass.family() != PassFamily::Inline);
        let mut flatten = Vec::new();
        for _ in 0..8 {
            flatten.extend([
                crate::INLINE_NONINTERPOSABLE,
                crate::SIMPLIFY_CFG,
                crate::CANONICALIZE,
                crate::INSTCOMBINE,
                crate::DCE,
            ]);
        }
        let steps = flatten.len();
        let mut all: Vec<Step<'a>> = (length + 1..=length + steps).rev().zip(flatten).collect();
        all.extend(passes);
        passes = all;
    }
    Ok(passes)
}

/// Return `None` for the ordinary fast path, otherwise execute scoped schedules.
pub(super) fn run(
    module: &mut Module,
    defaults: &[&dyn Pass],
    context: OptimizationContext,
    mut report: Option<&mut OptimizationReport>,
    trace: &mut Trace<'_, '_, '_>,
) -> Option<Result<(), OptError>> {
    if !module
        .functions
        .iter()
        .any(|f| f.attrs.optnone || f.attrs.flatten || !f.attrs.optimize.is_empty())
    {
        return None;
    }
    Some((|| {
        // Resolve every schedule before mutation. Preserve the original functions
        // on both success and error; reports use the same raw runner as usual.
        let schedules = module
            .functions
            .iter()
            .map(|f| selected(f, defaults))
            .collect::<Result<Vec<_>, _>>()?;
        let mut positions = vec![0; schedules.len()];
        let mut scoped: Vec<ScopedPass<'_>> = Vec::new();
        let mut order = Vec::new();
        // Merge plan frontiers, never moving a pass ahead of an earlier pass in
        // that function's plan. The plan with the most of its preset left goes
        // first. Plans that skip passes then wait for the others, and module
        // passes in the common rest see all their functions at once.
        // All annotations share the same analysis cache, canonical restoration,
        // verification and reporting manager.
        while let Some((_, pass)) = schedules
            .iter()
            .zip(&positions)
            .filter_map(|(plan, &position)| plan.get(position).copied())
            .reduce(|first, next| if next.0 > first.0 { next } else { first })
        {
            let mut functions = keel_ir::fxhash::FxHashSet::default();
            for ((function, plan), position) in
                module.functions.iter().zip(&schedules).zip(&mut positions)
            {
                if plan
                    .get(*position)
                    .is_some_and(|&(_, next)| std::ptr::eq(next, pass))
                {
                    functions.insert(function.name.clone());
                    *position += 1;
                }
            }
            // Equivalent schedules share an instance so unchanged passes keep
            // their cache entries across repeated rounds.
            let index = scoped
                .iter()
                .position(|candidate| {
                    std::ptr::eq(candidate.pass, pass) && candidate.functions == functions
                })
                .unwrap_or_else(|| {
                    scoped.push(ScopedPass { pass, functions });
                    scoped.len() - 1
                });
            order.push(index);
        }
        // A function whose plan ended earlier can become dead after another
        // plan's final rewrite. Only plans requesting GC participate; all other
        // bodies remain roots, including explicit O0/optnone bodies.
        let functions = module
            .functions
            .iter()
            .zip(&schedules)
            .filter(|(_, plan)| {
                plan.iter()
                    .any(|&(_, pass)| same(pass, crate::UNUSED_FUNCTIONS))
            })
            .map(|(function, _)| function.name.clone())
            .collect::<keel_ir::fxhash::FxHashSet<_>>();
        if !functions.is_empty() {
            order.push(scoped.len());
            scoped.push(ScopedPass {
                pass: crate::UNUSED_FUNCTIONS,
                functions,
            });
        }
        let passes: Vec<&dyn Pass> = order
            .iter()
            .map(|&index| &scoped[index] as &dyn Pass)
            .collect();
        crate::execute_pipeline(module, &passes, context, report.as_deref_mut(), trace)
    })())
}
