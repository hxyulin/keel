//! Pass two-word integer structs as two words where the C ABI already does.
//!
//! System V x86-64 and AAPCS64 both give such a struct the next two argument
//! registers when two are left, exactly as they would place two `i64`
//! arguments. Splitting the parameter then changes no register, so it is safe
//! for any function, called from anywhere, and each function decides from the
//! signature alone. A struct that does not fit goes on the stack whole, which
//! two words would not, and stays `byval`.
//!
//! A struct result of this kind comes back in two registers, exactly as two
//! `i64` results do.
//!
//! As a pair of values the struct can stay in registers. As a `byval` or `sret`
//! address it needs memory in the caller and in the callee.
use crate::private_aggregate::{CLEANUP, flags, load_words, offset, pair, store_words};
use crate::{ModuleContext, VectorTarget};
use keel_ir::fxhash::FxHashSet;
use keel_ir::{
    AbiParam, CallConv, Function, FunctionAttrs, InsertPoint, Inst, InstData, MemoryFlags, Module,
    Purpose, Signature, Type, Value,
};

/// Changed modules are cleaned up at once: the inliner that follows would
/// otherwise count the homes a split adds.
#[derive(Debug)]
pub(crate) struct WordPairs;
impl crate::Pass for WordPairs {
    fn name(&self) -> &'static str {
        "word-pairs"
    }
    fn description(&self) -> &'static str {
        "pass two-word integer structs as words where the C ABI uses registers"
    }
    fn run(&self, _: &mut Function, _: &crate::OptimizationContext) -> bool {
        false
    }
    fn cleanup_passes(&self) -> &'static [&'static dyn crate::Pass] {
        CLEANUP
    }
    fn run_module(&self, module: &mut Module, context: &mut ModuleContext<'_>) -> Option<bool> {
        Some(run(module, context))
    }
}

struct Split {
    /// The parameters that become two words. Without the result address, when
    /// `result` is set.
    params: Vec<bool>,
    /// Whether the result comes back as two words.
    result: bool,
    sig: Signature,
}

fn returns_pair(sig: &Signature) -> bool {
    matches!(sig.params.first(), Some(AbiParam { purpose: Purpose::Sret(l), .. }) if pair(l))
}

/// The signature that names the words `sig` passes in registers.
fn split(sig: &Signature, target: VectorTarget) -> Option<Split> {
    let registers = match target {
        VectorTarget::X86Sse2 => 6,
        VectorTarget::Aarch64Neon => 8,
        VectorTarget::Portable => return None,
    };
    if sig.cc != CallConv::C
        || sig.variadic
        || sig.returns_twice
        || sig.x86_vector_abi.is_some()
        || !sig
            .params
            .iter()
            .any(|p| matches!(&p.purpose, Purpose::ByVal(l) | Purpose::Sret(l) if pair(l)))
    {
        return None;
    }
    let result = returns_pair(sig);
    let mut used = 0;
    let mut chosen = Vec::with_capacity(sig.params.len());
    let mut params = Vec::with_capacity(sig.params.len() + 2);
    for p in &sig.params[usize::from(result)..] {
        let words = match &p.purpose {
            Purpose::ByVal(l) if pair(l) && used + 2 <= registers => 2,
            // The registers another struct takes depend on its shape, so
            // stop here.
            Purpose::ByVal(_) => registers,
            // An upper bound: AAPCS64 has a register of its own for it.
            Purpose::Sret(_) => 1,
            Purpose::Normal if p.ty.is_float() || p.ty.is_vector() => 0,
            Purpose::Normal if p.ty == Type::I128 => registers,
            Purpose::Normal => 1,
        };
        let splits = matches!(&p.purpose, Purpose::ByVal(_)) && words == 2;
        used += words;
        chosen.push(splits);
        if splits {
            params.extend([AbiParam::new(Type::I64), AbiParam::new(Type::I64)]);
        } else {
            params.push(p.clone());
        }
    }
    // AArch64 calls read the structs that go on the stack first. Loading the
    // others before the call would change which of two bad addresses faults.
    if target == VectorTarget::Aarch64Neon
        && params
            .iter()
            .any(|p| matches!(p.purpose, Purpose::ByVal(_)))
    {
        return None;
    }
    let mut returns = sig.returns.clone();
    if result {
        returns = vec![AbiParam::new(Type::I64); 2];
    }
    (result || chosen.contains(&true)).then(|| Split {
        params: chosen,
        result,
        sig: Signature {
            params,
            returns,
            ..sig.clone()
        },
    })
}

/// Facts name parameters by position, which a split would shift.
fn positional(attrs: &FunctionAttrs) -> bool {
    !attrs.contract.parameters.is_empty() || !attrs.contract.parameter_ranges.is_empty()
}

fn run(m: &mut Module, context: &mut ModuleContext<'_>) -> bool {
    if context.target == VectorTarget::Portable
        || !m.files.is_empty()
        || !m.debug_types.is_empty()
        || !m.debug_globals.is_empty()
    {
        return false;
    }
    let target = context.target;
    let wanted = |sig: &Signature| split(sig, target).is_some();
    if !m.functions.iter().any(|f| {
        wanted(&f.sig)
            || f.callees().any(|(_, d)| wanted(&d.sig))
            || f.signatures().any(|(_, sig)| wanted(sig))
    }) {
        return false;
    }

    // A definition and its declarations keep one signature, so leave a
    // function alone everywhere if any of them cannot change.
    let mut kept: FxHashSet<String> = FxHashSet::default();
    kept.extend(
        m.decls
            .iter()
            .filter(|d| positional(&d.attrs))
            .map(|d| d.name.clone()),
    );
    for f in &m.functions {
        let own = !(context.enabled)(f);
        if own {
            kept.extend(f.callees().map(|(_, d)| d.name.clone()));
        }
        kept.extend(
            f.callees()
                .filter(|(_, d)| positional(&d.attrs))
                .map(|(_, d)| d.name.clone()),
        );
        let entry = f.entry_block();
        let mut fixed = own
            || positional(&f.attrs)
            || !f.restrict_params.is_empty()
            || !f.debug_vars.is_empty();
        for (_, inst) in f.layout_insts() {
            let data = f.inst_data(inst);
            fixed |= data.branch_dests().iter().any(|d| Some(d.block) == entry);
            match data {
                InstData::Call { func, args } if args.has_explicit_abi() => {
                    kept.insert(f.callee(*func).name.clone());
                }
                // The results would be stored on the normal edge only.
                InstData::Invoke { func, args, .. }
                    if args.has_explicit_abi() || returns_pair(&f.callee(*func).sig) =>
                {
                    kept.insert(f.callee(*func).name.clone());
                }
                // Caller and callee must agree on the result.
                InstData::ReturnCall { func, .. } if returns_pair(&f.callee(*func).sig) => {
                    kept.insert(f.callee(*func).name.clone());
                    fixed = true;
                }
                InstData::ReturnCallIndirect { sig, .. } => {
                    fixed |= returns_pair(f.signature(*sig));
                }
                _ => {}
            }
        }
        if fixed {
            kept.insert(f.name.clone());
        }
    }

    context.changed.clear();
    context.changed.resize(m.functions.len(), false);
    for (index, f) in m.functions.iter_mut().enumerate() {
        if (context.enabled)(f) {
            context.changed[index] = rewrite(f, &kept, target);
        }
    }
    for d in &mut m.decls {
        if !kept.contains(&d.name)
            && let Some(split) = split(&d.sig, target)
        {
            d.sig = split.sig;
        }
    }
    context.changed.contains(&true)
}

fn rewrite(f: &mut Function, kept: &FxHashSet<String>, target: VectorTarget) -> bool {
    let mut changed = false;
    let calls: Vec<_> = f
        .layout_insts()
        .filter_map(|(_, inst)| {
            let sig = match f.inst_data(inst) {
                InstData::Call { func, .. }
                | InstData::Invoke { func, .. }
                | InstData::ReturnCall { func, .. } => {
                    let callee = f.callee(*func);
                    if kept.contains(&callee.name) {
                        return None;
                    }
                    &callee.sig
                }
                InstData::CallIndirect { sig, args, .. } if !args.has_explicit_abi() => {
                    f.signature(*sig)
                }
                InstData::ReturnCallIndirect { sig, .. } if !returns_pair(f.signature(*sig)) => {
                    f.signature(*sig)
                }
                _ => return None,
            };
            Some((inst, split(sig, target)?))
        })
        .collect();
    for (inst, split) in calls {
        rewrite_call(f, inst, split);
        changed = true;
    }
    let callees: Vec<_> = f
        .callees()
        .filter(|(_, d)| !kept.contains(&d.name))
        .filter_map(|(id, d)| Some((id, split(&d.sig, target)?.sig)))
        .collect();
    for (id, sig) in callees {
        f.callee_mut(id).sig = sig;
        changed = true;
    }
    if !kept.contains(&f.name)
        && let Some(split) = split(&f.sig, target)
    {
        rewrite_definition(f, split);
        changed = true;
    }
    changed
}

fn rewrite_call(f: &mut Function, inst: Inst, split: Split) {
    let mut data = f.inst_data(inst).clone();
    let (InstData::Call { args, .. }
    | InstData::Invoke { args, .. }
    | InstData::ReturnCall { args, .. }
    | InstData::CallIndirect { args, .. }
    | InstData::ReturnCallIndirect { args, .. }) = &mut data
    else {
        unreachable!("only calls were collected");
    };
    let values = &args[usize::from(split.result)..];
    let address = split.result.then(|| args[0]);
    *args = load_words(f, inst, values, &split.params).into();
    if let InstData::CallIndirect { sig, .. } | InstData::ReturnCallIndirect { sig, .. } = &mut data
    {
        *sig = f.import_signature(split.sig);
    } else if let InstData::Call { func, .. } = data {
        // The results follow the declaration.
        f.callee_mut(func).sig = split.sig;
    }
    let Some(address) = address else {
        *f.inst_data_mut(inst) = data;
        return;
    };
    let at = InsertPoint::Before(inst);
    let call = f.insert_inst(at, data);
    let words = [f.inst_results(call)[0], f.inst_results(call)[1]];
    store_pair(f, at, address, words, MemoryFlags::default());
    f.remove_inst(inst);
}

fn store_pair(
    f: &mut Function,
    at: InsertPoint,
    address: Value,
    [low, high]: [Value; 2],
    flags: MemoryFlags,
) {
    let next = offset(f, at, address);
    for (addr, value) in [(address, low), (next, high)] {
        f.insert_inst(at, InstData::Store { addr, value, flags });
    }
}

fn rewrite_definition(f: &mut Function, split: Split) {
    let old = std::mem::replace(&mut f.sig, split.sig);
    let mut params = &old.params[..];
    if split.result {
        // The callee fills in a home of its own and returns what it holds.
        params = &params[1..];
        let entry = f.entry_block().expect("a definition has an entry");
        let address = f.block_params(entry)[0];
        let slot = f.create_stack_slot(16, 8);
        let at = InsertPoint::Before(f.block_insts(entry)[0]);
        let home = f.insert_inst(at, InstData::StackAddr { slot });
        let home = f.first_result(home);
        if f.resolve(address) == address {
            f.replace_all_uses(address, home);
        }
        f.remove_block_param(entry, 0);
        let returns: Vec<_> = f
            .layout_insts()
            .map(|(_, inst)| inst)
            .filter(|&inst| matches!(f.inst_data(inst), InstData::Return { .. }))
            .collect();
        for inst in returns {
            let at = InsertPoint::Before(inst);
            let next = offset(f, at, home);
            let args = [home, next].map(|addr| {
                let load = f.insert_inst(
                    at,
                    InstData::Load {
                        ty: Type::I64,
                        addr,
                        flags: flags(),
                    },
                );
                f.first_result(load)
            });
            *f.inst_data_mut(inst) = InstData::Return { args: args.into() };
        }
    }
    store_words(f, &split.params, params);
}
