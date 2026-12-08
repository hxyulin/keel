//! Bounded private two-word byval transport. Full runs it through the
//! conditional cleanup entry point, `private-aggregate-cleanup`.
//!
//! Each call snapshots both words immediately before the call. Each byval
//! parameter gets its own fresh, naturally aligned callee home: arbitrary
//! mutation, address comparisons, forwarding and capture retain byval semantics.
//! This is deliberately not pointer substitution or a nocapture inference.
//! Mixed ARM register/stack byval signatures are excluded to preserve source
//! read/fault order on both supported targets. Sret is preserved verbatim;
//! result transport optimization is out of scope.
use keel_ir::fxhash::{FxHashMap, FxHashSet};
use keel_ir::{
    AbiParam, BinaryOp, DataItem, Function, InsertPoint, InstData, Layout, MemoryEffects,
    MemoryFlags, Module, Purpose, Signature, Symbol, Type, Value,
};

/// Keep cleanup coupled to transport: modules without a rewritten signature
/// must not acquire another, unrelated round of scalar/stack optimization.
#[derive(Debug)]
pub struct PrivateAggregateCleanup;
impl crate::Pass for PrivateAggregateCleanup {
    fn name(&self) -> &'static str {
        "private-aggregate-cleanup"
    }
    fn description(&self) -> &'static str {
        "scalarize private two-word transport and clean up only changed modules"
    }
    fn run(&self, _: &mut Function, _: &crate::OptimizationContext) -> bool {
        false
    }
    fn cleanup_passes(&self) -> &'static [&'static dyn crate::Pass] {
        CLEANUP
    }
    fn run_module(
        &self,
        module: &mut Module,
        context: &mut crate::ModuleContext<'_>,
    ) -> Option<bool> {
        Some(run_scoped(module, context.enabled) != 0)
    }
}

const CLEANUP: &[&dyn crate::Pass] = &[
    &crate::BuiltinPass::new(
        "stack-forward",
        "forward stack values without pointer reinterpretation",
        |f, _| crate::stack_forward::run(f),
    ),
    crate::STACK_PROMOTE,
    crate::CANONICALIZE,
    crate::INSTCOMBINE,
    crate::DCE,
];

pub fn run_with_cleanup(module: &mut Module) -> bool {
    if run(module) == 0 {
        return false;
    }
    for f in &mut module.functions {
        for pass in CLEANUP {
            pass.run(f, &crate::OptimizationContext::default());
        }
    }
    true
}

const MAX_FUNCTION_INSTS: usize = 50_000;
const MAX_VALUES: usize = 100_000;
const MAX_MODULE_WORK: usize = 2_000_000;
const MAX_PARAMS: usize = 32;

#[derive(Clone)]
struct Plan {
    old: Signature,
    new: Signature,
    split: Vec<bool>,
}
pub(crate) fn pair(l: &Layout) -> bool {
    // Match structural shapes without expanding arbitrary layouts/leaves.
    matches!(l, Layout::Array(t, 2) if **t == Layout::Scalar(Type::I64))
        || matches!(l, Layout::Struct(fs) if fs.as_slice() == [Layout::Scalar(Type::I64), Layout::Scalar(Type::I64)])
}
// Restricted projection of Apple ARM64 arg_locs, only for signatures whose
// byval layouts have already been checked as exact two-i64 pairs. Keep this
// local to avoid an opt -> codegen dependency. Normal FP/vector arguments use
// a separate bank; sret uses result registers or x8, never argument GPRs.
// ARM move_args reads OnStack pairs first, then deferred InRegs pairs. SysV
// move_args reads both kinds immediately in parameter order (including when
// sret consumes rdi or register exhaustion rolls an aggregate onto the stack).
// Thus a register pair followed by a stack pair is the only source-order
// inversion in this restricted domain. Reject the whole signature on *both*
// targets; do not redefine the IR's potentially trapping read semantics.
fn source_order_preserved(sig: &Signature) -> bool {
    let mut ints = 0usize;
    let mut register_pair = false;
    for p in &sig.params {
        match &p.purpose {
            Purpose::ByVal(_) => {
                if ints + 2 <= 8 {
                    ints += 2;
                    register_pair = true;
                } else {
                    ints = 8;
                    if register_pair {
                        return false;
                    }
                }
            }
            Purpose::Normal if !p.ty.is_float() && !p.ty.is_vector() => {
                ints = (ints + if p.ty == Type::I128 { 2 } else { 1 }).min(8);
            }
            _ => {}
        }
    }
    true
}
fn split_param(param: &AbiParam) -> bool {
    matches!(&param.purpose, Purpose::ByVal(layout) if pair(layout))
}

fn candidate(f: &Function) -> bool {
    f.local
        && !f.attrs.weak
        && !f.weak_odr
        && !f.sig.variadic
        && !f.sig.returns_twice
        && f.sig.params.len() <= MAX_PARAMS
        && f.num_values() <= MAX_VALUES
        && f.debug_vars.is_empty()
        && f.restrict_params.is_empty()
        // Splitting a byval parameter changes later argument positions. Until
        // this pass remaps scoped pointer facts, leave those definitions alone.
        && f.attrs.contract.parameters.is_empty()
        && f.attrs.contract.parameter_ranges.is_empty()
        && f.sig.params.iter().any(split_param)
}

fn plan(f: &Function) -> Option<Plan> {
    if !candidate(f) {
        return None;
    }
    // Do not weaken an over-aligned access contract or add assumptions about
    // atomic/variadic facilities. Without address closure, reject the entire
    // definition even when the access may use an unrelated pointer.
    if f.layout_insts().any(|(_, i)| match f.inst_data(i) {
        InstData::Load { flags, .. } | InstData::Store { flags, .. } => flags.align > 8,
        InstData::AtomicLoad { .. }
        | InstData::AtomicStore { .. }
        | InstData::AtomicRmw { .. }
        | InstData::AtomicCas { .. }
        | InstData::VaArg { .. }
        | InstData::AggregateVaArg { .. } => true,
        _ => false,
    }) {
        return None;
    }
    let entry = f.entry_block()?;
    // Entry arguments are replaced, so exclude entry backedges explicitly.
    if f.layout_insts().any(|(_, i)| {
        f.inst_data(i)
            .branch_dests()
            .iter()
            .any(|d| d.block == entry)
    }) {
        return None;
    }
    // No other aggregate shape is silently changed.
    if f.sig
        .params
        .iter()
        .any(|p| matches!(&p.purpose, Purpose::ByVal(l) if !pair(l)))
    {
        return None;
    }
    if !source_order_preserved(&f.sig) {
        return None;
    }
    let split: Vec<_> = f.sig.params.iter().map(split_param).collect();
    let mut new = f.sig.clone();
    new.params = f
        .sig
        .params
        .iter()
        .zip(&split)
        .flat_map(|(p, &s)| {
            if s {
                vec![AbiParam::new(Type::I64); 2]
            } else {
                vec![p.clone()]
            }
        })
        .collect();
    Some(Plan {
        old: f.sig.clone(),
        new,
        split,
    })
}
fn insert(f: &mut Function, at: InsertPoint, d: InstData) -> Value {
    let i = f.insert_inst(at, d);
    f.first_result(i)
}
fn offset(f: &mut Function, at: InsertPoint, base: Value) -> Value {
    let eight = insert(f, at, InstData::iconst(Type::I64, 8));
    insert(
        f,
        at,
        InstData::Binary {
            op: BinaryOp::Ptradd,
            args: [base, eight],
        },
    )
}
fn flags() -> MemoryFlags {
    MemoryFlags {
        align: 8,
        ..MemoryFlags::default()
    }
}

/// Input must be verified whole-module IR. Returns rewritten definitions.
/// Run before stack-forward/stack-promote/DCE; callers may subsequently opt in
/// to internal-fast-calls. No defaults or calling conventions change here.
/// Only exact [2 x i64] / {i64,i64} byval layouts qualify. Reject the entire
/// definition if its ARM placement mixes register and stack byval sources,
/// even when compiling for x86. All-register and all-stack sources retain
/// parameter order, with the low word read before the high word. Normal scalar
/// arguments may still span registers/stack; sret is not a byval source read.
pub fn run(m: &mut Module) -> usize {
    run_scoped(m, &|_| true)
}

fn run_scoped(m: &mut Module, enabled: &dyn Fn(&Function) -> bool) -> usize {
    if !m.files.is_empty() || !m.debug_types.is_empty() || !m.debug_globals.is_empty() {
        return 0;
    }
    if !m.functions.iter().any(|f| candidate(f) && enabled(f)) {
        return 0;
    }
    let mut work = 0usize;
    let mut blocked = FxHashSet::default();
    let mut seen = FxHashSet::default();
    for d in &m.decls {
        blocked.insert(d.name.clone());
    }
    for d in &m.data {
        if let Some(init) = &d.init {
            for item in &init.items {
                if let DataItem::Ptr { symbol, .. } | DataItem::RttiName { symbol } = item {
                    blocked.insert(symbol.clone());
                }
            }
        }
    }
    for f in &m.functions {
        if !seen.insert(f.name.clone()) {
            blocked.insert(f.name.clone());
        }
        if let Some(p) = &f.personality {
            blocked.insert(p.clone());
        }
        // Leave the function alone, and the signature of what it names.
        if !enabled(f) {
            blocked.insert(f.name.clone());
            blocked.extend(f.callees().map(|(_, callee)| callee.name.clone()));
        }
        let mut n = 0;
        for (_, i) in f.layout_insts() {
            n += 1;
            work = work.saturating_add(1);
            f.inst_data(i)
                .for_each_operand(|_| work = work.saturating_add(1));
            if work > MAX_MODULE_WORK {
                return 0;
            }
            if let InstData::Call { func, args } = f.inst_data(i)
                && args.has_explicit_abi()
            {
                blocked.insert(f.callee(*func).name.clone());
            }
            match f.inst_data(i) {
                // Textual symbols disable the module; intrinsic/frame facilities
                // exclude the containing definition from this prototype.
                // Lifetime markers scope other slots and are no facility.
                InstData::InlineAsm { .. } => return 0,
                d @ InstData::Intrinsic { .. } if !d.is_lifetime_marker() => {
                    blocked.insert(f.name.clone());
                }
                InstData::SymbolAddr {
                    symbol: Symbol::Func(id),
                } => {
                    blocked.insert(f.callee(*id).name.clone());
                }
                InstData::ReturnCall { func, .. } | InstData::Invoke { func, .. } => {
                    blocked.insert(f.callee(*func).name.clone());
                }
                InstData::Call { func, .. } if f.callee(*func).sig.returns_twice => return 0,
                InstData::CallIndirect { sig, .. } if f.signature(*sig).returns_twice => return 0,
                _ => {}
            }
        }
        // Huge callers are excluded too, since insertion uses linear Vec shifts.
        if n > MAX_FUNCTION_INSTS || f.num_values() > MAX_VALUES {
            return 0;
        }
    }
    let mut plans: FxHashMap<_, _> = m
        .functions
        .iter()
        .filter(|f| !blocked.contains(&f.name))
        .filter_map(|f| plan(f).map(|p| (f.name.clone(), p)))
        .collect();
    if plans.is_empty() {
        return 0;
    }
    // Validate *all* stored contracts, including unused callee declarations,
    // before mutating anything. Unknown/mismatched callers block a definition.
    for f in &m.functions {
        for (_, d) in f.callees() {
            if plans.get(&d.name).is_some_and(|p| {
                p.old != d.sig
                    || !d.attrs.contract.parameters.is_empty()
                    || !d.attrs.contract.parameter_ranges.is_empty()
            }) {
                blocked.insert(d.name.clone());
            }
        }
    }
    plans.retain(|name, _| !blocked.contains(name));
    if plans.is_empty() {
        return 0;
    }
    let references_plan = |f: &Function| {
        f.callees()
            .any(|(_, callee)| plans.contains_key(&callee.name))
    };
    let mut growth = 0usize;
    for f in &m.functions {
        let mut added = plans
            .get(&f.name)
            .map_or(0, |p| p.split.iter().filter(|&&b| b).count() * 5);
        if references_plan(f) {
            for (_, i) in f.layout_insts() {
                if let InstData::Call { func, .. } = f.inst_data(i)
                    && let Some(p) = plans.get(&f.callee(*func).name)
                {
                    added = added.saturating_add(p.split.iter().filter(|&&b| b).count() * 4);
                }
            }
        }
        growth = growth.saturating_add(added);
        if added > 4096 || growth > 100_000 {
            return 0;
        }
    }
    for f in &mut m.functions {
        if !references_plan(f) && !plans.contains_key(&f.name) {
            continue;
        }
        // Rewrite calls before definitions so recursive calls snapshot original
        // byval homes as well. All inserted loads precede any callee writes.
        let calls: Vec<_> = f
            .layout_insts()
            .filter_map(|(_, i)| {
                if let InstData::Call { func, args } = f.inst_data(i) {
                    plans
                        .get(&f.callee(*func).name)
                        .map(|p| (i, args.clone(), p.clone()))
                } else {
                    None
                }
            })
            .collect();
        for (i, args, p) in calls {
            let at = InsertPoint::Before(i);
            let mut new = Vec::new();
            for (v, split) in args.iter().copied().zip(p.split) {
                if split {
                    // Byval supplies bytes, not an explicit source-address
                    // alignment promise. Only the fresh home is known aligned.
                    let lo = insert(
                        f,
                        at,
                        InstData::Load {
                            ty: Type::I64,
                            addr: v,
                            flags: MemoryFlags::default(),
                        },
                    );
                    let hi_addr = offset(f, at, v);
                    let hi = insert(
                        f,
                        at,
                        InstData::Load {
                            ty: Type::I64,
                            addr: hi_addr,
                            flags: MemoryFlags::default(),
                        },
                    );
                    new.extend([lo, hi]);
                } else {
                    new.push(v);
                }
            }
            if let InstData::Call { args, .. } = f.inst_data_mut(i) {
                *args = new.into();
            }
        }
        let updates: Vec<_> = f
            .callees()
            .filter_map(|(id, d)| plans.get(&d.name).map(|p| (id, p.new.clone())))
            .collect();
        for (id, sig) in updates {
            f.callee_mut(id).sig = sig;
        }
        let Some(p) = plans.get(&f.name) else {
            continue;
        };
        let entry = f.entry_block().unwrap();
        let at = InsertPoint::Before(f.block_insts(entry)[0]);
        let prefix = f.block_insts(entry).to_vec();
        let mut homes = FxHashMap::default();
        let old = f.block_params(entry).to_vec();
        for index in (0..old.len()).rev() {
            f.remove_block_param(entry, index);
        }
        for ((v, split), param) in old.into_iter().zip(&p.split).zip(&p.old.params) {
            if *split {
                let lo = f.append_block_param(entry, Type::I64);
                let hi = f.append_block_param(entry, Type::I64);
                let slot = f.create_stack_slot(16, 8);
                let base = insert(f, at, InstData::StackAddr { slot });
                f.insert_inst(
                    at,
                    InstData::Store {
                        addr: base,
                        value: lo,
                        flags: flags(),
                    },
                );
                let hi_addr = offset(f, at, base);
                f.insert_inst(
                    at,
                    InstData::Store {
                        addr: hi_addr,
                        value: hi,
                        flags: flags(),
                    },
                );
                homes.insert(base, ([lo, hi], 0usize));
                if f.resolve(v) == v {
                    f.replace_all_uses(v, base);
                }
            } else {
                let new = f.append_block_param(entry, param.ty);
                // Dead/aliased original entry parameters need no substitution.
                if f.resolve(v) == v {
                    f.replace_all_uses(v, new);
                }
            }
        }
        // Forward exact entry-prefix i64 reads from the snapshot words. Stop at
        // the first effect that could mutate/capture a home; do not infer alias
        // freedom or nocapture from another parameter or call. Other reads and
        // arbitrary later mutations still use the independently rebuilt homes.
        for i in prefix.into_iter().take(128) {
            match f.inst_data(i).clone() {
                InstData::Load {
                    ty: Type::I64,
                    addr,
                    flags,
                } if !flags.volatile => {
                    if let Some(&(words, off @ (0 | 8))) = homes.get(&f.resolve(addr)) {
                        let result = f.first_result(i);
                        if f.resolve(result) == result {
                            f.replace_all_uses(result, words[off / 8]);
                            // This exact read is of our initialized fixed home,
                            // hence cannot fault. Ordinary DCE conservatively
                            // retains potentially trapping loads.
                            f.remove_inst(i);
                        }
                    }
                }
                InstData::Load { flags, .. } if !flags.volatile => {}
                InstData::Binary {
                    op: BinaryOp::Ptradd,
                    args,
                } => {
                    if let Some(&(words, off)) = homes.get(&f.resolve(args[0]))
                        && let Some(imm) = crate::ir_match::int_const(f, args[1])
                        && let Ok(delta) = usize::try_from(imm)
                        && let Some(off) = off.checked_add(delta).filter(|&o| o <= 16)
                    {
                        let result = f.first_result(i);
                        if f.resolve(result) == result {
                            homes.insert(result, (words, off));
                        }
                    }
                }
                data if data.memory_effects() == MemoryEffects::None => {}
                _ => break,
            }
        }
        f.sig = p.new.clone();
    }
    plans.len()
}
