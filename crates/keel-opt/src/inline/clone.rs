//! Copies a callee body into its caller at one call site.
use crate::ir_edit::import_with_attrs;
use keel_ir::fxhash::FxHashMap;
use keel_ir::{
    BlockCall, Clause, DebugScope, EntityRef, Function, InsertPoint, Inst, InstData, Intrinsic,
    Purpose, StackSlot, Symbol, Type,
};

/// Bound each direct-index table to 32 KiB for the current four-byte handles.
/// Callees with large dead handle arenas retain sparse storage.
const DENSE_HANDLE_LIMIT: usize = 4096;

/// Block and value cloning both remap dense, function-local entity handles.
/// Neither map is iterated, so its representation does not order emitted IR.
enum CloneMap<K, V> {
    Dense(Vec<Option<V>>),
    Sparse(FxHashMap<K, V>),
}

impl<K: EntityRef + std::hash::Hash, V: Copy> CloneMap<K, V> {
    fn new(bound: usize) -> Self {
        if bound <= DENSE_HANDLE_LIMIT {
            Self::Dense(vec![None; bound])
        } else {
            Self::Sparse(FxHashMap::default())
        }
    }

    fn get(&self, key: K) -> Option<V> {
        match self {
            Self::Dense(values) => values[key.index()],
            Self::Sparse(values) => values.get(&key).copied(),
        }
    }

    fn insert(&mut self, key: K, value: V) {
        match self {
            Self::Dense(values) => values[key.index()] = Some(value),
            Self::Sparse(values) => {
                values.insert(key, value);
            }
        }
    }
}

impl<K: EntityRef + std::hash::Hash, V> std::ops::Index<&K> for CloneMap<K, V> {
    type Output = V;
    fn index(&self, key: &K) -> &V {
        match self {
            Self::Dense(values) => values[key.index()]
                .as_ref()
                .expect("callee entity has a clone"),
            Self::Sparse(values) => &values[key],
        }
    }
}

pub(super) fn byval_copy_chunks(size: u64) -> impl Iterator<Item = (u64, Type)> {
    let mut offset = 0;
    std::iter::from_fn(move || {
        let remaining = size - offset;
        let (bytes, ty) = match remaining {
            0 => return None,
            1 => (1, Type::I8),
            2..=3 => (2, Type::I16),
            4..=7 => (4, Type::I32),
            _ => (8, Type::I64),
        };
        let chunk = (offset, ty);
        offset += bytes;
        Some(chunk)
    })
}

// Promotion leaves dead slots in the arena. Cost and cloning must agree on
// which slots need storage and whether to add lifetime markers.
#[derive(Clone, Copy)]
pub(super) enum InlineSlot {
    Dead,
    // Debug and aggregate va_arg homes, or a slot with its own markers.
    Live,
    // Reuse the first entry-block address when possible. Otherwise the
    // inliner creates an address and charges for it.
    Mark(Option<Inst>),
}

pub(super) fn inline_stack_slots(callee: &Function) -> Vec<InlineSlot> {
    use InlineSlot::*;
    let mut slots = vec![Dead; callee.num_stack_slots()];
    if slots.is_empty() {
        return slots;
    }
    for var in &callee.debug_vars {
        slots[var.slot.index()] = Live;
    }
    let entry = callee.entry_block().expect("an inlined callee has a body");
    for (block, inst) in callee.layout_insts() {
        match *callee.inst_data(inst) {
            InstData::StackAddr { slot } => {
                let state = &mut slots[slot.index()];
                if matches!(state, Dead) {
                    *state = Mark(None);
                }
                if matches!(state, Mark(None))
                    && block == entry
                    && callee.resolve(callee.first_result(inst)) == callee.first_result(inst)
                {
                    *state = Mark(Some(inst));
                }
            }
            InstData::AggregateVaArg { home, .. } => slots[home.index()] = Live,
            InstData::Intrinsic { .. } => {
                if let Some(slot) = callee.lifetime_marker_slot(inst) {
                    slots[slot.index()] = Live;
                }
            }
            _ => {}
        }
    }
    slots
}

pub(super) fn two_functions(
    functions: &mut [Function],
    caller: usize,
    callee: usize,
) -> (&mut Function, &Function) {
    assert_ne!(caller, callee);
    if caller < callee {
        let (low, high) = functions.split_at_mut(callee);
        (&mut low[caller], &high[0])
    } else {
        let (low, high) = functions.split_at_mut(caller);
        (&mut high[0], &low[callee])
    }
}

pub(super) fn inline_call(caller: &mut Function, call: Inst, callee: &Function) {
    inline_call_before(caller, call, callee, &[]);
}

/// [`inline_call`] for a call whose block continues with the detached `rest`.
pub(super) fn inline_call_before(
    caller: &mut Function,
    call: Inst,
    callee: &Function,
    rest: &[Inst],
) {
    caller.attrs.preserve_memory_faults |= callee.attrs.preserve_memory_faults;
    let origin = caller.inst_loc(call);
    let call_block = caller.inst_block(call);
    let continuation = caller.create_block();
    let results = caller.inst_results(call).to_vec();
    for old in results {
        let new = caller.append_block_param(continuation, caller.value_type(old));
        caller.replace_all_uses(old, new);
    }
    // At an invoke, `unwind` is the site's landing pad. The invoke ends its
    // block, so the continuation only jumps to the normal destination, which
    // takes the results as it did before: the continuation is its only way
    // in from the site.
    let (mut args, unwind) = match caller.inst_data(call).clone() {
        InstData::Call { args, .. } => {
            let position = caller.inst_index(call);
            caller.move_insts_to_end(call_block, position + 1, continuation);
            caller.attach_insts(continuation, rest);
            (args, None)
        }
        InstData::Invoke { args, dests, .. } => {
            assert!(rest.is_empty(), "an invoke ends its block");
            let [normal, unwind] = *dests;
            let jump = caller.append_inst(continuation, InstData::Jump { dest: normal });
            caller.set_inst_loc(jump, origin);
            (args, Some(unwind))
        }
        _ => unreachable!("only direct calls and invokes are inlined"),
    };
    args.iter_mut().for_each(|v| *v = caller.resolve(*v));
    // Each new slot lives from just before its first write until control
    // returns to the continuation. A path that never returns needs no end.
    let mut lifetimes = Vec::new();
    // Copy every byte, including padding. All snapshots precede callee effects.
    for (arg, param) in args.iter_mut().zip(&callee.sig.params) {
        if let Purpose::ByVal(layout) = &param.purpose {
            let size = layout.size();
            let slot = caller.create_stack_slot(size.max(1) as u32, layout.align() as u32);
            let dst = caller.ins(InsertPoint::Before(call)).stack_addr(slot);
            caller
                .ins(InsertPoint::Before(call))
                .intrinsic(Intrinsic::LifetimeStart, &[dst]);
            lifetimes.push(dst);
            for (offset, ty) in byval_copy_chunks(size) {
                let mut src_at = *arg;
                let mut dst_at = dst;
                if offset != 0 {
                    let n = caller
                        .ins(InsertPoint::Before(call))
                        .iconst(Type::I64, offset as i64);
                    src_at = caller.ins(InsertPoint::Before(call)).ptradd(*arg, n);
                    dst_at = caller.ins(InsertPoint::Before(call)).ptradd(dst, n);
                }
                let value = caller.ins(InsertPoint::Before(call)).load(ty, src_at);
                caller.ins(InsertPoint::Before(call)).store(value, dst_at);
            }
            *arg = dst;
        }
    }
    let storage = inline_stack_slots(callee);
    let mut slots = CloneMap::new(storage.len());
    for ((slot, data), state) in callee.stack_slots().zip(&storage) {
        if !matches!(state, InlineSlot::Dead) {
            slots.insert(slot, caller.create_stack_slot(data.size, data.align));
        }
    }
    // Import arenas are dense, in handle order. Keep contracts and facts
    // on the caller's existing calls.
    let refs: Vec<_> = callee
        .callees()
        .map(|(_, decl)| import_with_attrs(caller, &decl.name, &decl.sig, &decl.attrs))
        .collect();
    let data: Vec<_> = callee
        .data_symbols()
        .map(|(_, name)| caller.import_data(name))
        .collect();
    let sigs: Vec<_> = callee
        .signatures()
        .map(|(_, sig)| caller.import_signature(sig.clone()))
        .collect();
    // IR has lexical scopes but no inline-subroutine metadata. Keep callee
    // source lines in a fresh lexical subtree beneath the caller's call site.
    // A callee without lines or variables needs none, and loop passes leave a
    // function with scopes alone.
    let root = DebugScope::new(caller.debug_scopes.len());
    let mut scopes = Vec::new();
    let callee_scopes: &[_] = if callee.locs().is_empty()
        && callee.debug_vars.is_empty()
        && callee.debug_values.is_empty()
    {
        &[]
    } else {
        caller.debug_scopes.push(origin.and_then(|l| l.scope));
        &callee.debug_scopes
    };
    for parent in callee_scopes {
        let scope = DebugScope::new(caller.debug_scopes.len());
        caller
            .debug_scopes
            .push(Some(parent.map_or(root, |p| scopes[p.index()])));
        scopes.push(scope);
    }
    for var in &callee.debug_vars {
        let mut var = var.clone();
        var.slot = slots[&var.slot];
        var.scope = Some(var.scope.map_or(root, |s| scopes[s.index()]));
        // A callee parameter is a local variable in the caller, not a formal.
        var.param = false;
        caller.debug_vars.push(var);
    }
    let analysis = crate::analysis::get(callee);
    let dom = &analysis.dom;
    let mut blocks = CloneMap::new(callee.num_blocks());
    let mut values = CloneMap::new(callee.num_values());
    for &old in dom.rpo() {
        let new = caller.create_block();
        blocks.insert(old, new);
        for &v in callee.block_params(old) {
            values.insert(v, caller.append_block_param(new, callee.value_type(v)));
        }
    }
    // The caller block that ends each callee block, when an invoke split it.
    let mut split_ends = Vec::new();
    // Whether the copy holds an invoke, a landing pad or an `eh_typeid`.
    let mut handles_exceptions = false;
    for &block in dom.rpo() {
        let mut dest = blocks[&block];
        for &old in callee.block_insts(block) {
            let mut inst = callee.inst_data(old).clone();
            let mut split = None;
            // An invoke can pass its own results on its normal edge. They
            // have no copy until the instruction does, so those arguments
            // leave the edge here and return below, at the same places.
            let mut own_results = Vec::new();
            if let InstData::Invoke { dests, .. } = &mut inst {
                let results = callee.inst_results(old);
                let mut at = 0;
                dests[0].args.retain(|&arg| {
                    let own = results.iter().position(|&r| r == callee.resolve(arg));
                    own_results.extend(own.map(|n| (at, n)));
                    at += 1;
                    own.is_none()
                });
            }
            inst.for_each_operand_mut(|v| *v = values[&callee.resolve(*v)]);
            for edge in inst.branch_dests_mut() {
                edge.block = blocks[&edge.block];
            }
            match &mut inst {
                InstData::StackAddr { slot } | InstData::AggregateVaArg { home: slot, .. } => {
                    *slot = slots[slot]
                }
                InstData::SymbolAddr { symbol } => {
                    *symbol = match *symbol {
                        Symbol::Func(r) => Symbol::Func(refs[r.index()]),
                        Symbol::Data(r) => Symbol::Data(data[r.index()]),
                    }
                }
                InstData::Call { func, args } => {
                    let unwinds = !callee.callee(*func).attrs.nounwind;
                    *func = refs[func.index()];
                    // An exception that left the callee through this call
                    // reached the site's landing pad. The copy has no frame
                    // of its own, so the call itself names the pad. The rest
                    // of the callee block continues in a block that only
                    // this invoke enters, where its results are defined.
                    if let Some(unwind) = unwind.as_ref().filter(|_| unwinds) {
                        let next = caller.create_block();
                        inst = InstData::Invoke {
                            func: *func,
                            args: std::mem::take(args),
                            dests: Box::new([
                                BlockCall {
                                    cold: false,
                                    block: next,
                                    args: Vec::new(),
                                },
                                unwind.clone(),
                            ]),
                        };
                        split = Some(next);
                    }
                }
                InstData::CallIndirect { sig, .. } => *sig = sigs[sig.index()],
                InstData::Invoke { func, .. } => {
                    *func = refs[func.index()];
                    handles_exceptions = true;
                }
                InstData::LandingPad { clauses } => {
                    for clause in clauses {
                        if let Clause::Catch(Some(typeinfo)) = clause {
                            *typeinfo = data[typeinfo.index()];
                        }
                    }
                    handles_exceptions = true;
                }
                InstData::EhTypeid { typeinfo } => {
                    *typeinfo = data[typeinfo.index()];
                    handles_exceptions = true;
                }
                InstData::Return { args } => {
                    inst = InstData::Jump {
                        dest: BlockCall {
                            cold: false,
                            block: continuation,
                            args: args.clone(),
                        },
                    }
                }
                _ => {}
            }
            let new = caller.append_inst(dest, inst);
            for (&old_v, &new_v) in callee
                .inst_results(old)
                .iter()
                .zip(caller.inst_results(new))
            {
                values.insert(old_v, new_v);
            }
            if !own_results.is_empty() {
                let results = caller.inst_results(new).to_vec();
                let args = &mut caller.inst_data_mut(new).branch_dests_mut()[0].args;
                for (at, n) in own_results {
                    args.insert(at, results[n]);
                }
            }
            let loc = callee
                .inst_loc(old)
                .map(|mut l| {
                    l.scope = Some(l.scope.map_or(root, |s| scopes[s.index()]));
                    l
                })
                .or(origin);
            caller.set_inst_loc(new, loc);
            if let Some(next) = split {
                dest = next;
            }
        }
        if dest != blocks[&block] {
            split_ends.push((block, dest));
        }
    }
    // The callee's invokes and landing pads came along unchanged, so the
    // caller's frame answers for them with the callee's personality.
    if handles_exceptions {
        let personality = callee.personality.as_ref().expect("an invoke has one");
        match &caller.personality {
            Some(own) => assert_eq!(own, personality, "one frame has one personality"),
            None => caller.personality = Some(personality.clone()),
        }
    }
    for var in &callee.debug_values {
        let mut var = var.clone();
        var.value = var
            .live_value(callee)
            .and_then(|b| b.remap(|v| values.get(v)));
        var.scope = Some(var.scope.map_or(root, |s| scopes[s.index()]));
        var.param = None;
        caller.debug_values.push(var);
    }
    // Mark each callee slot that has no markers of its own, reusing the
    // callee's entry-block address when it has one.
    for (i, state) in storage.into_iter().enumerate() {
        let InlineSlot::Mark(address) = state else {
            continue;
        };
        let slot = StackSlot::new(i);
        let address = match address {
            Some(old) => {
                let new = values[&callee.first_result(old)];
                let keel_ir::ValueDef::Result(def, _) = caller.value_def(new) else {
                    unreachable!("a cloned stack_addr is an instruction result")
                };
                let block = caller.inst_block(def);
                let next = caller.block_insts(block)[caller.inst_index(def) + 1];
                caller
                    .ins(InsertPoint::Before(next))
                    .intrinsic(Intrinsic::LifetimeStart, &[new]);
                new
            }
            None => {
                let address = caller
                    .ins(InsertPoint::Before(call))
                    .stack_addr(slots[&slot]);
                caller
                    .ins(InsertPoint::Before(call))
                    .intrinsic(Intrinsic::LifetimeStart, &[address]);
                address
            }
        };
        lifetimes.push(address);
    }
    let head = caller.block_insts(continuation)[0];
    for &address in &lifetimes {
        caller
            .ins(InsertPoint::Before(head))
            .intrinsic(Intrinsic::LifetimeEnd, &[address]);
    }
    caller.remove_inst(call);
    let jump = caller.append_inst(
        call_block,
        InstData::Jump {
            dest: BlockCall {
                cold: false,
                block: blocks[&callee.entry_block().unwrap()],
                args: args.to_vec(),
            },
        },
    );
    caller.set_inst_loc(jump, origin);
    if let Some(mut counts) = caller.profile.take()
        && let Some(source) = &callee.profile
        && let Some(&site) = counts.blocks.get(call_block.index())
        && let Some(entry) = callee.entry_block()
        && let Some(&invocations) = source.blocks.get(entry.index())
        && invocations != 0
        && source.blocks.len() == callee.num_blocks()
        && source.edges.len() == callee.num_blocks()
        && counts.edges.get(call_block.index()).is_some()
    {
        let scale = |weight: u64| {
            let denominator = u128::from(invocations);
            let scaled = (u128::from(weight) * u128::from(site) + denominator / 2) / denominator;
            u64::try_from(scaled).unwrap_or(u64::MAX)
        };
        counts.blocks.resize(caller.num_blocks(), 0);
        counts.edges.resize_with(caller.num_blocks(), Vec::new);
        counts.edges[continuation.index()] =
            std::mem::replace(&mut counts.edges[call_block.index()], vec![site]);
        if unwind.is_some() {
            // Only the normal edge of the invoke leaves the continuation.
            counts.edges[continuation.index()].truncate(1);
        }
        let mut returns = 0u64;
        for &old in dom.rpo() {
            let new = blocks[&old].index();
            let count = scale(source.blocks[old.index()]);
            counts.blocks[new] = count;
            if callee
                .block_insts(old)
                .last()
                .is_some_and(|&inst| matches!(callee.inst_data(inst), InstData::Return { .. }))
            {
                counts.edges[new] = vec![count];
                returns = returns.saturating_add(count);
            } else {
                counts.edges[new] = source.edges[old.index()]
                    .iter()
                    .copied()
                    .map(scale)
                    .collect();
            }
        }
        counts.blocks[continuation.index()] = returns.min(site);
        // A callee block that invokes split: every part runs as often as the
        // block did, no count says how often a call unwound, and the last
        // part keeps the block's own edges.
        for &(old, end) in &split_ends {
            let mut part = blocks[&old];
            let count = counts.blocks[part.index()];
            let edges = std::mem::take(&mut counts.edges[part.index()]);
            while part != end {
                counts.edges[part.index()] = vec![count, 0];
                let term = *caller.block_insts(part).last().expect("a terminator");
                part = caller.inst_data(term).branch_dests()[0].block;
                counts.blocks[part.index()] = count;
            }
            counts.edges[end.index()] = edges;
        }
        caller.profile = Some(counts);
    }
}

#[cfg(test)]
mod byval_tests {
    use super::*;

    use crate::inline::cost::{byval_copy_cost, code_size, inline_cost};
    use crate::inline::run_with_report;

    #[test]
    fn inline_remaps_observations_without_keeping_dead_code_alive() {
        let mut module = keel_ir::parse(
            r#"
file f0 = "inline.c"
dtype dt0 = base "int" signed 4
dtype dt1 = struct "Pair" 8 { "a" dt0 0, "b" dt0 4 }
func @callee(i32) -> i32 {
    dvalue "arg" dt0 v0 param 0
    dvalue "dead" dt0 v1
    dvalue "pair" dt1 v0, v1
block0(v0: i32):
    v1 = iadd v0, v0 !f0:2:4
    return v0 !f0:3:4
}
func @caller(i32) -> i32 {
block0(v0:i32):
    v1 = call @callee(v0) !f0:6:4
    return v1
}
"#,
        )
        .unwrap();
        let (caller, callee) = two_functions(&mut module.functions, 1, 0);
        let call = caller.block_insts(caller.entry_block().unwrap())[0];
        inline_call(caller, call, callee);
        assert!(
            caller
                .debug_values
                .iter()
                .all(|v| v.param.is_none() && v.scope.is_some())
        );
        let keel_ir::DebugBinding::Scalar(mapped) = caller.debug_values[1].value.unwrap() else {
            panic!()
        };
        assert!(caller.is_value_defined(mapped));
        let keel_ir::DebugBinding::Scalar(arg) = caller.debug_values[0].value.unwrap() else {
            panic!()
        };
        assert_eq!(
            caller.debug_values[2].value,
            Some(keel_ir::DebugBinding::Pair([arg, mapped]))
        );
        assert!(crate::dce::run(caller));
        assert!(!caller.is_value_defined(mapped));
        assert!(
            caller
                .to_string()
                .contains("dvalue \"pair\" dt1 unavailable in ds0")
        );
        assert!(
            caller
                .to_string()
                .contains("dvalue \"dead\" dt0 unavailable in ds0")
        );
        keel_ir::verify_module(&module).unwrap();
        keel_ir::verify_module(&keel_ir::parse(&module.to_string()).unwrap()).unwrap();
    }

    #[test]
    fn inline_scales_profile_for_the_cloned_site() {
        let mut module = keel_ir::parse(
            "func @callee(i8) -> i64 {
block0(v0: i8):
    brif v0, block1, block2
block1:
    v1 = iconst.i64 1
    return v1
block2:
    v2 = iconst.i64 2
    return v2
}
func @caller(i8) -> i64 {
block0(v0: i8):
    v1 = call @callee(v0)
    return v1
}",
        )
        .unwrap();
        let (caller, callee) = two_functions(&mut module.functions, 1, 0);
        let call = caller.block_insts(caller.entry_block().unwrap())[0];
        caller.profile = Some(Box::new(keel_ir::function::FunctionProfile {
            blocks: vec![30],
            edges: vec![vec![]],
        }));
        let mut callee = callee.clone();
        callee.profile = Some(Box::new(keel_ir::function::FunctionProfile {
            blocks: vec![100, 70, 30],
            edges: vec![vec![70, 30], vec![], vec![]],
        }));
        inline_call(caller, call, &callee);
        let profile = caller.profile.as_ref().unwrap();
        let [entry, continuation, cloned_entry, _, _] = profile.blocks[..] else {
            panic!("expected the caller, continuation and three cloned blocks");
        };
        assert_eq!([entry, continuation, cloned_entry], [30, 30, 30]);
        assert_eq!(profile.edges[0], [30]);
        assert_eq!(profile.edges[2], [21, 9]);
        assert_eq!(callee.profile.as_ref().unwrap().blocks, [100, 70, 30]);
    }
    #[test]
    fn inline_at_an_invoke_keeps_one_count_per_block_and_edge() {
        let mut module = keel_ir::parse(
            "decl @personality()
decl @may(i64) -> i64
func @callee(i8, i64) -> i64 {
block0(v0: i8, v1: i64):
    v2 = call @may(v1)
    v3 = call @may(v2)
    brif v0, block1, block2
block1:
    return v3
block2:
    return v2
}
func @caller(i8, i64) -> i64 personality @personality {
block0(v0: i8, v1: i64):
    v2 = invoke @callee(v0, v1), block1, block2
block1:
    return v2
block2:
    v3, v4 = landingpad cleanup
    trap
}",
        )
        .unwrap();
        let (caller, callee) = two_functions(&mut module.functions, 1, 0);
        let call = caller.block_insts(caller.entry_block().unwrap())[0];
        caller.profile = Some(Box::new(keel_ir::function::FunctionProfile {
            blocks: vec![30, 29, 1],
            edges: vec![vec![29, 1], vec![], vec![]],
        }));
        let mut callee = callee.clone();
        callee.profile = Some(Box::new(keel_ir::function::FunctionProfile {
            blocks: vec![100, 70, 30],
            edges: vec![vec![70, 30], vec![], vec![]],
        }));
        inline_call(caller, call, &callee);
        let caller = &module.functions[1];
        keel_ir::verify(caller).unwrap();
        let profile = caller.profile.as_ref().unwrap();
        assert_eq!(profile.blocks.len(), caller.num_blocks());
        for block in caller.blocks() {
            let term = *caller.block_insts(block).last().unwrap();
            assert_eq!(
                profile.edges[block.index()].len(),
                caller.inst_data(term).branch_dests().len(),
                "{block}"
            );
        }
        // The site, the normal destination, the pad, the continuation, the
        // callee's three blocks in reverse postorder, then the two blocks
        // its invokes split off.
        assert_eq!(profile.blocks, [30, 29, 1, 30, 30, 9, 21, 30, 30]);
        assert_eq!(profile.edges[0], [30]);
        assert_eq!(profile.edges[3], [29]);
        assert_eq!(profile.edges[4], [30, 0]);
        assert_eq!(profile.edges[7], [30, 0]);
        assert_eq!(profile.edges[8], [21, 9]);
    }
    #[test]
    fn dense_and_sparse_clone_maps_preserve_values_across_dead_arenas() {
        use keel_ir_interp::{Interpreter, Outcome, Val};
        for padded in [false, true] {
            let mut module = keel_ir::parse(
                "func @callee(i64) -> i64 {
entry(v0:i64):
 v1 = iconst.i64 1
 v2 = iadd v0,v1
 return v2
}
func @root(i64) -> i64 {
entry(v0:i64):
 v1 = call @callee(v0)
 return v1
}
",
            )
            .unwrap();
            if padded {
                let callee = &mut module.functions[0];
                let entry = callee.entry_block().unwrap();
                let term = *callee.block_insts(entry).last().unwrap();
                for _ in 0..DENSE_HANDLE_LIMIT {
                    let dead = callee
                        .insert_inst(InsertPoint::Before(term), InstData::iconst(Type::I64, 0));
                    callee.remove_inst(dead);
                }
                let dead: Vec<_> = (0..DENSE_HANDLE_LIMIT)
                    .map(|_| callee.create_block())
                    .collect();
                callee.remove_blocks(&dead);
            }
            keel_ir::verify_module(&module).unwrap();
            let (caller, callee) = two_functions(&mut module.functions, 1, 0);
            let call = caller.block_insts(caller.entry_block().unwrap())[0];
            inline_call(caller, call, callee);
            keel_ir::verify(caller).unwrap();
            for input in [0u64, 7, u64::MAX] {
                let result = Interpreter::for_function(caller)
                    .call("root", &[Val::int(Type::I64, input as i128)]);
                let Outcome::Return(values) = result else {
                    panic!("cloned function did not return: {result:?}");
                };
                assert_eq!(values[0].as_u128(), Some(input.wrapping_add(1) as u128));
            }
        }
    }

    #[test]
    fn copy_cost_matches_real_emitted_ir_for_every_supported_size() {
        for size in 1..=128 {
            // i8 fields give every byte size without aggregate tail padding.
            let fields = vec!["i8"; size].join(", ");
            let mut module = keel_ir::parse(&format!(
                "func @h(ptr byval {{{fields}}}) local {{\nblock0(v0: ptr):\n return\n}}\nfunc @f(ptr) {{\nblock0(v0: ptr):\n call @h(v0)\n return\n}}"
            ))
            .unwrap();
            keel_ir::verify_module(&module).unwrap();
            let before = code_size(&module.functions[1]);
            assert!(run_with_report(&mut module).changed);
            keel_ir::verify_module(&module).unwrap();
            let caller = &module.functions[1];
            assert_eq!(
                code_size(caller) - before,
                1 + byval_copy_cost(size as u64),
                "net growth for size {size}",
            );
            // The snapshot lives from before its copy to the continuation.
            let markers = caller
                .layout_insts()
                .filter(|&(_, i)| caller.inst_data(i).is_lifetime_marker())
                .count();
            assert_eq!(markers, 2, "size {size}");
            // This block contains only the snapshot and the jump replacing
            // the call. Count real IR, independently of the chunk iterator.
            let insts: Vec<_> = caller
                .block_insts(caller.entry_block().unwrap())
                .iter()
                .copied()
                .filter(|&i| !caller.inst_data(i).is_lifetime_marker())
                .collect();
            assert!(matches!(
                caller.inst_data(*insts.last().unwrap()),
                InstData::Jump { .. }
            ));
            assert_eq!(byval_copy_cost(size as u64), insts.len() - 1, "size {size}");
            let copied_bytes: u64 = insts
                .iter()
                .filter_map(|&inst| match caller.inst_data(inst) {
                    InstData::Load { .. } => Some(
                        caller
                            .value_type(caller.inst_results(inst)[0])
                            .bytes()
                            .unwrap() as u64,
                    ),
                    _ => None,
                })
                .sum();
            assert_eq!(copied_bytes, size as u64);
        }
    }

    #[test]
    fn dead_declarations_do_not_discount_required_byval_snapshots() {
        let mut module = keel_ir::parse(
            "func @helper(ptr byval [2 x i64]) local {
 ss0 = stack_slot 32, align 8
block0(v0: ptr):
 return
}
func @caller(ptr) {
block0(v0: ptr):
 call @helper(v0)
 return
}",
        )
        .unwrap();
        keel_ir::verify_module(&module).unwrap();
        assert_eq!(
            inline_cost(&module.functions[0]),
            (1 + byval_copy_cost(16), 16)
        );
        let (caller, callee) = two_functions(&mut module.functions, 1, 0);
        let call = caller.block_insts(caller.entry_block().unwrap())[0];
        inline_call(caller, call, callee);
        assert_eq!(caller.num_stack_slots(), 1);
        assert_eq!(caller.stack_slots().next().unwrap().1.size, 16);
        assert_eq!(
            caller
                .layout_insts()
                .filter(|&(_, i)| matches!(caller.inst_data(i), InstData::Load { .. }))
                .count(),
            2,
            "the potentially trapping byval source reads remain"
        );
        keel_ir::verify_module(&module).unwrap();
    }

    #[test]
    fn implicit_aggregate_va_arg_home_is_charged_and_remapped() {
        let mut module = keel_ir::parse(
            "func @helper(ptr) -> ptr alwaysinline local {
 ss0 = stack_slot 16, align 8
 ss1 = stack_slot 16, align 8
 ss2 = stack_slot 16, align 8
block0(v0: ptr):
 v1 = va_arg_aggregate [2 x i64], v0, ss2
 return v1
}
func @caller(ptr) -> ptr {
 ss0 = stack_slot 8, align 8
block0(v0: ptr):
 v1 = call @helper(v0)
 return v1
}",
        )
        .unwrap();
        keel_ir::verify_module(&module).unwrap();
        assert_eq!(inline_cost(&module.functions[0]), (2, 16));
        // Unlike a scalar va_arg, this aggregate operation has an explicit
        // activation-local home, which must survive without a StackAddr.
        crate::run_passes(&mut module, &["inline"]).unwrap();
        let caller = &module.functions[1];
        assert_eq!(caller.num_stack_slots(), 2);
        let home = caller
            .layout_insts()
            .find_map(|(_, i)| match caller.inst_data(i) {
                InstData::AggregateVaArg { home, .. } => Some(*home),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            home.index(),
            1,
            "the old home ss2 gets a fresh caller identity"
        );
        assert_eq!(caller.stack_slots().nth(home.index()).unwrap().1.size, 16);
        keel_ir::verify_module(&module).unwrap();
    }

    #[test]
    fn zero_size_byval_inlining_creates_valid_stack_slot() {
        let mut module = keel_ir::parse(
            "func @helper(ptr byval {[0 x f64x1]}) -> ptr x86_vector_abi(gnu) local {
block0(v0: ptr):
 return v0
}
func @caller(ptr) -> ptr x86_vector_abi(gnu) {
block0(v0: ptr):
 v1 = call @helper(v0)
 return v1
}",
        )
        .unwrap();
        keel_ir::verify_module(&module).unwrap();
        crate::run_passes(&mut module, &["inline"]).unwrap();
        let caller = &module.functions[1];
        assert!(
            !caller
                .layout_insts()
                .any(|(_, i)| matches!(caller.inst_data(i), InstData::Call { .. })),
            "expected helper to inline:\n{module}"
        );
        assert!(caller.stack_slots().all(|(_, s)| s.size > 0));
        keel_ir::verify_module(&module).unwrap();
    }

    #[test]
    fn copy_chunks_keep_wide_loads_and_odd_tails() {
        for (size, expected) in [
            (1, vec![Type::I8]),
            (7, vec![Type::I32, Type::I16, Type::I8]),
            (8, vec![Type::I64]),
            (9, vec![Type::I64, Type::I8]),
            (15, vec![Type::I64, Type::I32, Type::I16, Type::I8]),
            (16, vec![Type::I64, Type::I64]),
            (128, vec![Type::I64; 16]),
        ] {
            assert_eq!(
                byval_copy_chunks(size)
                    .map(|(_, ty)| ty)
                    .collect::<Vec<_>>(),
                expected
            );
        }
        // Empty aggregates are rejected by IR verification; preserve the
        // emitter's stack_addr-only behavior if invoked on an empty layout.
        assert_eq!(byval_copy_chunks(0).count(), 0);
        assert_eq!(byval_copy_cost(0), 1);
    }
}

#[cfg(test)]
mod import_tests {
    use super::*;

    #[test]
    fn importing_an_existing_callee_preserves_its_ordered_policy_once() {
        let mut module = keel_ir::parse("decl @work(i64) -> i64 cold optimize(\"Os\")\nfunc @helper(i64) -> i64 local {\nblock0(v0:i64):\n v1 = call @work(v0)\n return v1\n}\nfunc @caller(i64) -> i64 {\nblock0(v0:i64):\n v1 = call @work(v0)\n v2 = call @helper(v1)\n return v2\n}\n").unwrap();
        let (caller, callee) = two_functions(&mut module.functions, 1, 0);
        let call = caller
            .layout_insts()
            .find_map(|(_, inst)| match caller.inst_data(inst) {
                InstData::Call { func, .. } if caller.callee(*func).name == "helper" => Some(inst),
                _ => None,
            })
            .unwrap();
        inline_call(caller, call, callee);
        let work = caller.callees().find(|(_, d)| d.name == "work").unwrap().1;
        assert_eq!(work.attrs.optimize.iter().count(), 1);
        keel_ir::verify_module(&module).unwrap();
    }
}
