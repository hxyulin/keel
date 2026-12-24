//! Size limits, callee profitability and the cost of inlining one callee.
use super::InlineLimits;
use super::clone::{InlineSlot, byval_copy_chunks, inline_stack_slots};
use crate::ir_match::{at_most, plain_word_or_pointer};
use keel_ir::fxhash::FxHashMap;
use keel_ir::{BinaryOp, CallConv, Function, Inst, InstData, Intrinsic, Purpose, Type, ValueDef};

/// The instructions an intrinsic in a priority or cheap-helper callee adds
/// beyond its own, or `None` when it can become a call. Codegen calls libc
/// only for the memory intrinsics; small-memory expands a short
/// constant-length copy or fill into loads and stores, charged like a
/// by-value snapshot. Eligibility has already rejected the other intrinsics
/// a template cannot contain.
fn call_free_intrinsic_cost(f: &Function, inst: Inst) -> Option<usize> {
    match f.inst_data(inst) {
        InstData::Intrinsic {
            id: Intrinsic::Memcpy | Intrinsic::Memmove | Intrinsic::Memset | Intrinsic::Memcmp,
            ..
        } => crate::small_memory::expanded_length(f, inst, crate::small_memory::MAX_BYTES)
            .map(byval_copy_cost),
        _ => Some(0),
    }
}

pub(super) const CHEAP_SITE_GROWTH: usize = 48;
pub(crate) const CHEAP_MODULE_GROWTH: usize = 4096;
pub(super) const CHEAP_MODULE_SITES: usize = 256;

// A cheap predicate or guarded single slow-call wrapper, independent of names
// and inline attributes. Charge all layout instructions and ABI snapshots;
// there is no speculative cleanup credit. Cloning preserves memory/trap order.
pub(super) fn cheap_helper(f: &Function, cost: usize, stack: u64) -> bool {
    if cost > CHEAP_SITE_GROWTH || stack > 64 || f.blocks().count() > 8 {
        return false;
    }
    let mut calls = 0;
    let mut predicate = false;
    let mut lowered = cost;
    for (_, i) in f.layout_insts() {
        match f.inst_data(i) {
            InstData::Icmp { .. } => predicate = true,
            InstData::Call { .. } => calls += 1,
            InstData::CallIndirect { .. } | InstData::Invoke { .. } => return false,
            InstData::Intrinsic { .. } => match call_free_intrinsic_cost(f, i) {
                Some(extra) => lowered += extra,
                None => return false,
            },
            _ => {}
        }
    }
    predicate && calls <= 1 && lowered <= CHEAP_SITE_GROWTH && acyclic_cfg(f)
}

// Contracting a recursive wrapper still adds branches, stack snapshots and
// live values to its caller. Large callers need a separate bounded allowance;
// ordinary profitable inlining and read-only leaf admission remain available.
pub(super) const MAX_SCC_CALLER_INSTRUCTIONS: usize = 8192;
// Full can expand a bounded set of cheap wrappers in an oversized caller.
// Charge these before cleanup, independently in each inlining round.
pub(super) const LARGE_WRAPPER_GROWTH: usize = 384;
pub(super) const LARGE_WRAPPER_STACK: u64 = 128;
pub(super) const LARGE_WRAPPER_SITE_STACK: u64 = 16;

pub(super) const MAX_INSTS: usize = 64;
pub(super) const MAX_BLOCKS: usize = 8;
pub(super) const MAX_STACK: u64 = 512;
pub(super) const MAX_GROWTH: usize = 2048;
pub(super) const MAX_CALLS: usize = 128;
// A call costs about this many instructions before its arguments and
// results: LLVM's call penalty of 25 at 5 per instruction. A callee that
// costs no more than its call does not count against MAX_CALLS.
pub(super) const CALL_SITE_COST: usize = 5;
pub(super) const MAX_MODULE_GROWTH: usize = 16_384;
// Balanced scales from the input allowances up to six ordinary modules.
pub(super) const MAX_MERGED_ROUND_GROWTH: usize = 6 * MAX_MODULE_GROWTH;
// Preserve the old three Full rounds' aggregate allowance for small modules.
pub(super) const FULL_MIN_MODULE_GROWTH: usize = 196_608;
// Charge at most 50% of entry IR above the small-module floor, across all rounds.
pub(super) const FULL_GROWTH_INPUT_DIVISOR: usize = 2;
pub(super) const HARD_STACK: u64 = 65_536;
// Every inlined site gets its own slots, and each recursion level pays for
// all of them. Cap the whole frame of a caller in a call cycle, measured
// live so later rounds see slots from earlier ones (LLVM uses 1024 too).
pub(super) const RECURSIVE_CALLER_STACK: u64 = 1024;

// Switches spend blocks on cheap returns. Admit only a small, acyclic integer
// leaf, charging every branch destination as well as every instruction. This
// is a structural exception to MAX_BLOCKS, not to binding or growth budgets.
pub(super) fn cheap_leaf_switch(f: &Function) -> bool {
    const BLOCKS: usize = 16;
    const EDGES: usize = 32;
    if f.blocks().take(BLOCKS + 1).count() > BLOCKS
        || f.layout_insts().count() > MAX_INSTS
        || f.stack_slots().next().is_some()
    {
        return false;
    }
    let mut weighted = 0;
    let mut edges = 0;
    let mut switch = false;
    for (_, i) in f.layout_insts() {
        let data = f.inst_data(i);
        match data {
            InstData::Iconst { .. }
            | InstData::Icmp { .. }
            | InstData::Return { .. }
            | InstData::Jump { .. }
            | InstData::Brif { .. } => {}
            InstData::Binary {
                op: BinaryOp::Iadd | BinaryOp::Isub | BinaryOp::And | BinaryOp::Or | BinaryOp::Xor,
                ..
            } => {}
            InstData::Switch { .. } => switch = true,
            _ => return false,
        }
        let destinations = data.branch_dests().len();
        edges += destinations;
        weighted += 1 + destinations;
        if edges > EDGES || weighted > MAX_INSTS {
            return false;
        }
    }
    if !switch {
        return false;
    }
    acyclic_cfg(f)
}

pub(super) fn acyclic_cfg(f: &Function) -> bool {
    // Check all laid-out blocks, including unreachable cycles. Use compact
    // layout indices rather than arena IDs: deleted blocks can leave holes.
    let blocks: Vec<_> = f.blocks().collect();
    let mut successors = vec![Vec::new(); blocks.len()];
    let mut indegree = vec![0; blocks.len()];
    for (index, &block) in blocks.iter().enumerate() {
        for &i in f.block_insts(block) {
            for dest in f.inst_data(i).branch_dests() {
                let j = blocks.iter().position(|&b| b == dest.block).unwrap();
                successors[index].push(j);
                indegree[j] += 1;
            }
        }
    }
    let mut ready: Vec<_> = (0..blocks.len()).filter(|&i| indegree[i] == 0).collect();
    let mut visited = 0;
    while let Some(i) = ready.pop() {
        visited += 1;
        for &j in &successors[i] {
            indegree[j] -= 1;
            if indegree[j] == 0 {
                ready.push(j);
            }
        }
    }
    visited == blocks.len()
}

// Full-only allowance for scalar address/index helpers. This does not infer
// memory safety or speculate loads: ordinary cloning retains flags and order.
// Count unreachable blocks and duplicate edges as well as executable layout.
pub(super) fn readonly_leaf(f: &Function) -> bool {
    readonly_leaf_with_slots(f, false)
}

fn readonly_leaf_with_slots(f: &Function, ignore_dead_slots: bool) -> bool {
    if f.blocks().count() > 16
        || f.layout_insts().count() > 96
        // The instruction filter below rejects stack_addr and aggregate
        // va_arg. Only debug homes can need a slot without either of them.
        || (f.num_stack_slots() != 0 && (!ignore_dead_slots || !f.debug_vars.is_empty()))
        || f.sig
            .params
            .iter()
            .any(|p| matches!(p.purpose, Purpose::ByVal(_)))
    {
        return false;
    }
    let mut edges = 0;
    let mut loads = 0;
    for (_, i) in f.layout_insts() {
        let data = f.inst_data(i);
        match data {
            InstData::Iconst { .. }
            | InstData::Icmp { .. }
            | InstData::Convert { .. }
            | InstData::SymbolAddr { .. }
            | InstData::Load { .. }
            | InstData::Select { .. }
            | InstData::Return { .. }
            | InstData::Jump { .. }
            | InstData::Brif { .. }
            | InstData::Switch { .. } => {}
            InstData::Binary {
                op:
                    BinaryOp::Iadd
                    | BinaryOp::Isub
                    | BinaryOp::Imul
                    | BinaryOp::Shl
                    | BinaryOp::Ushr
                    | BinaryOp::Sshr
                    | BinaryOp::Ptradd
                    | BinaryOp::And
                    | BinaryOp::Or
                    | BinaryOp::Xor,
                ..
            } => {}
            _ => return false,
        }
        loads += usize::from(matches!(data, InstData::Load { .. }));
        edges += data.branch_dests().len();
        if edges > 32 {
            return false;
        }
    }
    loads > 0 && acyclic_cfg(f)
}

/// Whether the result is a struct, written through an address or returned as
/// the words `word-pairs` makes of it.
pub(super) fn returns_aggregate(sig: &keel_ir::Signature) -> bool {
    sig.returns.len() > 1
        || sig
            .params
            .iter()
            .any(|p| matches!(p.purpose, Purpose::Sret(_)))
}

// Full-only one-edge SCC wrappers. An inline hint or aggregate result identifies
// the narrow wrapper domain; neither overrides legality or ordinary budgets.
// Candidate bodies stay frozen as callers. Admit only edges whose sole slow
// target is outside that domain, so contracting an incoming wrapper edge leaves
// a recursive slow edge, never another admitted wrapper site. In particular a
// wrapper cycle has no admissible member. Templates and sites are pass-frozen;
// each of Full's three rounds has the same finite call/module growth limits.
pub(super) fn small_scc_wrapper(f: &Function) -> bool {
    // A body that is never copied need not stay frozen.
    if f.attrs.noinline
        || !(f.attrs.inlinehint || returns_aggregate(&f.sig))
        || f.blocks().count() > MAX_BLOCKS
        || code_size(f) > MAX_INSTS
        || f.stack_slots().map(|(_, s)| u64::from(s.size)).sum::<u64>() > MAX_STACK
    {
        return false;
    }
    let mut calls = 0;
    let mut edges = 0;
    for (_, i) in f.layout_insts() {
        let data = f.inst_data(i);
        edges += data.branch_dests().len();
        match data {
            InstData::Call { func, .. } => {
                let decl = f.callee(*func);
                if decl.name == f.name {
                    return false;
                }
                calls += 1;
            }
            InstData::CallIndirect { .. }
            | InstData::ReturnCall { .. }
            | InstData::ReturnCallIndirect { .. }
            | InstData::Invoke { .. } => return false,
            _ => {}
        }
    }
    calls == 1 && edges <= 32 && acyclic_cfg(f)
}

pub(super) fn byval_copy_cost(size: u64) -> usize {
    // One stack_addr, a load/store per chunk, and an iconst plus two
    // ptradds for every chunk after the first. Eligibility bounds size to 128.
    1 + byval_copy_chunks(size)
        .map(|(offset, _)| if offset == 0 { 2 } else { 5 })
        .sum::<usize>()
}

// Include ABI snapshots in scheduling as well as admission. Full also gives
// guarded, writing hinted leaves this priority, so wrappers cannot crowd out
// cheap value helpers. This is a small structural priority class, not an
// alwaysinline budget exemption. Calls and
// cycles are excluded so a tiny wrapper cannot compete as a constructor leaf.
pub(super) fn tiny_priority_leaf(f: &Function) -> bool {
    if f.blocks().count() > 4 {
        return false;
    }
    let (mut cost, stack) = inline_cost(f);
    if stack > 64 || cost > 32 {
        return false;
    }
    for (_, i) in f.layout_insts() {
        match f.inst_data(i) {
            InstData::Call { .. } | InstData::CallIndirect { .. } | InstData::Invoke { .. } => {
                return false;
            }
            InstData::Intrinsic { .. } => match call_free_intrinsic_cost(f, i) {
                Some(extra) => cost += extra,
                None => return false,
            },
            _ => {}
        }
    }
    cost <= 32 && acyclic_cfg(f)
}

/// The instructions that emit code. Lifetime markers emit none, so no
/// inlining decision counts them.
pub(super) fn code_insts(f: &Function) -> impl Iterator<Item = Inst> + '_ {
    f.layout_insts()
        .map(|(_, i)| i)
        .filter(|&i| !f.inst_data(i).is_lifetime_marker())
}

pub(super) fn code_size(f: &Function) -> usize {
    // A lifetime marker always names a fixed stack slot.
    if f.num_stack_slots() == 0 {
        f.layout_insts().count()
    } else {
        code_insts(f).count()
    }
}

pub(super) fn inline_cost(callee: &Function) -> (usize, u64) {
    let mut cost = code_size(callee);
    let mut stack = 0;
    for ((_, data), state) in callee.stack_slots().zip(inline_stack_slots(callee)) {
        if !matches!(state, InlineSlot::Dead) {
            stack += u64::from(data.size);
        }
        // Charge only for the addresses we add, never for the markers.
        cost += usize::from(matches!(state, InlineSlot::Mark(None)));
    }
    for p in &callee.sig.params {
        if let Purpose::ByVal(l) = &p.purpose {
            cost += byval_copy_cost(l.size());
            stack += l.size();
        }
    }
    (cost, stack)
}

// These scanners can spend blocks on a bounded dispatch, a byte loop and
// exceptional return paths. Inlining keeps the caller's input pointer and
// returned cursor in the same register allocation.
fn small_pointer_scanner(f: &Function) -> bool {
    if !f.is_program_private()
        || f.sig.params.len() != 2
        || !f
            .sig
            .params
            .iter()
            .all(|p| p.ty == Type::Ptr && p.purpose == Purpose::Normal)
        || !matches!(f.sig.returns.as_slice(), [p] if p.ty == Type::Ptr && p.purpose == Purpose::Normal)
        || !at_most(f.blocks(), 16)
        || f.stack_slots().next().is_some()
    {
        return false;
    }
    let Some(entry) = f.entry_block() else {
        return false;
    };
    if !f.block_insts(entry).last().is_some_and(|&i| matches!(f.inst_data(i),
        InstData::Switch { cases, .. } if cases.len() == 2 && cases.iter().all(|&c| (0..=127).contains(&c))))
    {
        return false;
    }
    let mut calls = Vec::new();
    for (_, i) in f.layout_insts() {
        match f.inst_data(i) {
            InstData::Iconst { .. }
            | InstData::Icmp { .. }
            | InstData::SymbolAddr { .. }
            | InstData::Return { .. }
            | InstData::Jump { .. }
            | InstData::Brif { .. }
            | InstData::Switch { .. }
            | InstData::Binary {
                op: BinaryOp::Ptradd,
                ..
            }
            | InstData::Convert {
                op: keel_ir::ConvertOp::Sext | keel_ir::ConvertOp::Uext,
                ..
            } => {}
            InstData::Load {
                ty: Type::I8 | Type::Ptr,
                flags,
                ..
            } if !flags.volatile => {}
            InstData::Call { .. } if calls.len() < 2 => calls.push(i),
            _ => return false,
        }
    }
    !f.layout_insts().any(|(_, i)| {
        let mut used = false;
        f.inst_data(i).for_each_operand(|v| {
            used |= crate::ir_match::def(f, v).is_some_and(|d| calls.contains(&d));
        });
        used
    })
}

// Keep state-copy loops out of the early rounds, which would run the loop
// transforms and register-pressure growth independently at every call site.
pub(super) fn late_record_copy(f: &Function) -> bool {
    if !f.is_program_private()
        || !(6..=8).contains(&f.sig.params.len())
        || f.sig.params.iter().filter(|p| p.ty == Type::Ptr).count() < 3
        || f.sig.params.iter().any(|p| p.purpose != Purpose::Normal)
        || !matches!(f.sig.returns.as_slice(), [p] if p.ty == Type::I32 && p.purpose == Purpose::Normal)
        || !at_most(f.blocks(), 20)
        || !at_most(f.layout_insts(), 160)
        || f.stack_slots().next().is_some()
    {
        return false;
    }
    let mut calls = 0;
    for (_, inst) in f.layout_insts() {
        match f.inst_data(inst) {
            InstData::Call { .. } => calls += 1,
            InstData::CallIndirect { .. } | InstData::Invoke { .. } => return false,
            _ => {}
        }
    }
    if calls != 1 {
        return false;
    }
    let mut copies = 0;
    for block in f.blocks() {
        let insts = f.block_insts(block);
        let Some(&term) = insts.last() else { continue };
        if !f
            .inst_data(term)
            .branch_dests()
            .iter()
            .any(|d| d.block == block)
        {
            continue;
        }
        if insts.iter().any(|&inst| {
            if let InstData::Store { value, flags, .. } = *f.inst_data(inst)
                && !flags.volatile
                && let Some(load) = crate::ir_match::def(f, value)
            {
                return f.inst_block(load) == block && matches!(
                    f.inst_data(load), InstData::Load { ty, flags, .. }
                        if !flags.volatile && (matches!(ty, Type::I64 | Type::Ptr) || ty.is_vector())
                );
            }
            false
        }) {
            copies += 1;
        }
    }
    copies >= 2
}

// An entry switch may spread short record reads and writes across separate
// return blocks. Bound the complete decoder, including its out-of-line case.
fn compact_record_decoder(f: &Function) -> bool {
    if !f.is_program_private()
        || !f.sig.returns.is_empty()
        || !f
            .sig
            .params
            .iter()
            .map(|p| p.ty)
            .eq([Type::Ptr, Type::I32, Type::Ptr])
        || f.sig.params.iter().any(|p| p.purpose != Purpose::Normal)
        || f.stack_slots().next().is_some()
        || !at_most(f.blocks(), 16)
        || !at_most(code_insts(f), 208)
    {
        return false;
    }
    let Some(entry) = f.entry_block() else {
        return false;
    };
    let Some(&dispatch) = f.block_insts(entry).last() else {
        return false;
    };
    if !matches!(f.inst_data(dispatch), InstData::Switch { arg, cases, .. }
        if (8..=16).contains(&cases.len())
            && f.resolve(*arg) == f.block_params(entry)[1])
    {
        return false;
    }
    let mut calls = 0;
    let mut reads = false;
    let mut writes = false;
    for (_, inst) in f.layout_insts() {
        match f.inst_data(inst) {
            InstData::Load { flags, .. } if !flags.volatile => reads = true,
            InstData::Store { flags, .. } if !flags.volatile => writes = true,
            InstData::Call { .. } if f.inst_results(inst).is_empty() => calls += 1,
            InstData::Load { .. }
            | InstData::Store { .. }
            | InstData::Call { .. }
            | InstData::CallIndirect { .. }
            | InstData::Invoke { .. }
            | InstData::Intrinsic { .. } => return false,
            _ => {}
        }
    }
    reads && writes && calls <= 1 && acyclic_cfg(f)
}

/// After helpers inline, a numeric writer can be a leaf with many short
/// blocks for rounding, signs and exponents. Keep the buffer address and
/// the returned end pointer in the caller's allocation.
pub(super) fn float_buffer_writer(f: &Function) -> bool {
    if f.sig.cc != CallConv::Fast
        || !f.attrs.inlinehint
        || f.sig
            .params
            .iter()
            .chain(&f.sig.returns)
            .any(|p| p.purpose != Purpose::Normal)
        || !matches!(f.sig.params.as_slice(), [x, dst] if x.ty.is_float() && dst.ty == Type::Ptr)
        || !matches!(f.sig.returns.as_slice(), [end] if end.ty == Type::Ptr)
        || !at_most(f.blocks(), 48)
        || !at_most(code_insts(f), 576)
        || f.first_inst_loc().is_some()
        || !f.debug_vars.is_empty()
    {
        return false;
    }
    let Some(entry) = f.entry_block() else {
        return false;
    };
    let dst = f.block_params(entry)[1];
    let mut writes = false;
    for (_, i) in f.layout_insts() {
        match *f.inst_data(i) {
            InstData::Store { addr, flags, .. } if !flags.volatile => {
                writes |= f.resolve(addr) == dst
            }
            InstData::StackAddr { .. } | InstData::Store { .. } => return false,
            ref data if data.call_target().is_some() => return false,
            _ => {}
        }
    }
    writes && acyclic_cfg(f)
}

pub(super) fn writes_small_slot(f: &Function, call: Inst) -> bool {
    let InstData::Call { args, .. } = f.inst_data(call) else {
        return false;
    };
    let [_, dst] = &args[..] else {
        return false;
    };
    crate::ir_match::def(f, *dst).is_some_and(|i| {
        matches!(*f.inst_data(i), InstData::StackAddr { slot } if f.stack_slot(slot).size <= 64)
    })
}

/// Unrolled loops can have many short blocks. Inlining a helper that updates
/// several caller locals lets promotion carry the cursors across those blocks.
pub(super) fn stack_cursor_helper(f: &Function, limits: InlineLimits) -> bool {
    if !f.is_program_private()
        || !f.attrs.inlinehint
        || f.num_blocks() <= limits.callee_blocks * 2
        || f.attrs.preserve_memory_faults
        || !f.debug_vars.is_empty()
        || !f.sig.returns.is_empty()
        || !(2..=6).contains(&f.sig.params.len())
        || f.sig
            .params
            .iter()
            .any(|p| p.ty != Type::Ptr || p.purpose != Purpose::Normal)
        || !at_most(f.blocks(), 36)
        || f.stack_slots()
            .map(|(_, slot)| u64::from(slot.size))
            .sum::<u64>()
            > MAX_STACK
    {
        return false;
    }
    let Some(entry) = f.entry_block() else {
        return false;
    };
    let params = f.block_params(entry);
    let (mut read, mut written) = (0u8, 0u8);
    for (n, i) in code_insts(f).enumerate() {
        if n >= limits.callee_instructions.min(MAX_INSTS) * 2 {
            return false;
        }
        let (addr, mask) = match f.inst_data(i) {
            InstData::Load { addr, flags, .. } if !flags.volatile => (*addr, &mut read),
            InstData::Store { addr, flags, .. } if !flags.volatile => (*addr, &mut written),
            InstData::Load { .. } | InstData::Store { .. } => return false,
            _ => continue,
        };
        let addr = f.resolve(addr);
        if let Some(index) = params.iter().position(|&param| param == addr) {
            *mask |= 1 << index;
        }
    }
    (read & written).count_ones() >= 2
}

pub(super) fn stack_cursor_call(caller: &Function, call: Inst) -> bool {
    let InstData::Call { args, .. } = caller.inst_data(call) else {
        return false;
    };
    if !(2..=6).contains(&args.len())
        || caller.attrs.preserve_memory_faults
        || !caller.debug_vars.is_empty()
    {
        return false;
    }
    let mut slots = Vec::with_capacity(args.len());
    for &arg in args {
        let Some(def) = crate::ir_match::def(caller, arg) else {
            return false;
        };
        let InstData::StackAddr { slot } = *caller.inst_data(def) else {
            return false;
        };
        if caller.stack_slot(slot).size > 8 || slots.contains(&slot) {
            return false;
        }
        slots.push(slot);
    }
    true
}

pub(super) fn profitability_reason(
    f: &Function,
    full: bool,
    admit_aarch64_helpers: bool,
    limits: InlineLimits,
) -> Option<&'static str> {
    let scale = if f.attrs.inlinehint || f.attrs.hot {
        2
    } else {
        1
    };
    if f.attrs.alwaysinline
        || (full && readonly_leaf(f))
        || (admit_aarch64_helpers && compact_record_decoder(f))
    {
        return None;
    }
    if f.blocks().count() > limits.callee_blocks * scale
        && !cheap_leaf_switch(f)
        && !(admit_aarch64_helpers && small_pointer_scanner(f))
    {
        Some("profitability_blocks")
    } else if code_size(f) > limits.callee_instructions * scale {
        Some("profitability_instructions")
    } else if f.stack_slots().map(|(_, s)| u64::from(s.size)).sum::<u64>()
        > MAX_STACK * scale as u64
    {
        Some("profitability_stack_declaration_bytes")
    } else {
        None
    }
}

/// A merged caller can eliminate transport and tag checks in a helper that
/// exceeds the ordinary thresholds. Bound the whole clone, including the
/// slow paths. A single-use body can also disappear after the clone.
pub(super) fn merged_callee_fits(f: &Function, single_use: bool) -> bool {
    let (blocks, instructions) = if single_use { (36, 256) } else { (20, 112) };
    at_most(f.blocks(), blocks)
        && at_most(code_insts(f), instructions)
        && f.stack_slots().map(|(_, s)| u64::from(s.size)).sum::<u64>() <= MAX_STACK
}

/// Keep the larger merged admissions out of dispatch loops and limit
/// expansion in functions that have already absorbed many blocks.
pub(super) const MERGED_LARGE_CALLER_BLOCKS: usize = 200;
pub(super) const MERGED_LARGE_CALLER_SITE_GROWTH: usize = 40;

/// One call site and its callee, summarized for the budget check.
#[derive(Clone, Copy, Debug)]
pub(super) struct SiteCost {
    /// Instructions inlining adds, from [`inline_cost`].
    pub(super) insts: usize,
    /// Stack bytes inlining adds, from [`inline_cost`].
    pub(super) stack: u64,
    /// Arguments plus results of the call.
    pub(super) operands: usize,
    /// The caller's declared stack bytes, when the caller is in a call cycle.
    pub(super) recursive_caller_stack: Option<u64>,
    /// The callee may spend the cheap-helper reserve.
    pub(super) cheap_helper: bool,
    /// The call site or callee is `alwaysinline`.
    pub(super) requested: bool,
}

impl SiteCost {
    /// A callee that costs no more than its call does not grow the caller:
    /// it does not count against [`MAX_CALLS`] or either growth budget.
    pub(super) fn counts_as_call(&self) -> bool {
        self.insts > CALL_SITE_COST + self.operands
    }
}

/// What one caller has accepted so far.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct CallerLedger {
    pub(super) growth: usize,
    /// Inlined sites that [count as calls](SiteCost::counts_as_call).
    pub(super) calls: usize,
    pub(super) stack: u64,
}

/// What the module has accepted so far, against its ordinary limit and the
/// separate cheap-helper reserve.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ModuleLedger {
    pub(super) growth: usize,
    pub(super) limit: usize,
    pub(super) reserve_growth: usize,
    pub(super) reserve_sites: usize,
    pub(super) limits: InlineLimits,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Verdict {
    /// Inline the site, charging the cheap-helper reserve when `reserve`.
    Inline { reserve: bool },
    /// Only module growth denies the site: retry it from the reserve after
    /// the ordinary schedule.
    Defer,
    /// A budget denies the site; the reason names the budget.
    Reject(&'static str),
}

/// Applies the growth budgets to one site. `retry` marks a deferred site's
/// second visit, the only visit that may spend the reserve. A site no larger
/// than its call skips the growth budgets, and an `alwaysinline` site is
/// neither checked nor charged against the module budget; the caller budgets
/// and stack limits still apply to both.
pub(super) fn budget_verdict(
    site: &SiteCost,
    caller: &CallerLedger,
    module: &ModuleLedger,
    retry: bool,
) -> Verdict {
    let limits = &module.limits;
    let recursive_stack_ok = site.stack == 0
        || site
            .recursive_caller_stack
            .is_none_or(|stack| stack + site.stack <= RECURSIVE_CALLER_STACK);
    let grows = site.counts_as_call();
    let budget = if !recursive_stack_ok {
        Some("recursive_caller_stack_budget")
    } else if caller.calls >= limits.caller_calls && grows {
        Some("caller_call_count_budget")
    } else if grows && caller.growth + site.insts > limits.caller_growth {
        Some("caller_instruction_growth_budget")
    } else if grows && !site.requested && module.growth + site.insts > module.limit {
        Some("module_instruction_growth_budget")
    } else if caller.stack + site.stack > HARD_STACK {
        Some("caller_stack_growth_budget")
    } else {
        None
    };
    let cheap_candidate = site.cheap_helper
        && recursive_stack_ok
        && caller.calls < limits.caller_calls
        && caller.growth + site.insts <= limits.caller_growth
        && caller.stack + site.stack <= HARD_STACK;
    if !retry && budget == Some("module_instruction_growth_budget") && cheap_candidate {
        return Verdict::Defer;
    }
    let reserve = retry
        && cheap_candidate
        && module.reserve_growth + site.insts <= CHEAP_MODULE_GROWTH
        && module.reserve_sites < CHEAP_MODULE_SITES;
    match budget {
        Some(reason) if !reserve => Verdict::Reject(reason),
        _ => Verdict::Inline { reserve },
    }
}

/// Charges an inlined site to its caller and to the module budget the
/// verdict chose.
pub(super) fn charge(
    site: &SiteCost,
    caller: &mut CallerLedger,
    module: &mut ModuleLedger,
    reserve: bool,
) {
    caller.stack += site.stack;
    if !site.counts_as_call() {
        return;
    }
    caller.growth += site.insts;
    caller.calls += 1;
    if reserve {
        module.reserve_growth += site.insts;
        module.reserve_sites += 1;
    } else if !site.requested {
        module.growth += site.insts;
    }
}

#[cfg(test)]
mod budget_tests {
    use super::*;

    const SITE: SiteCost = SiteCost {
        insts: 20,
        stack: 16,
        operands: 2,
        recursive_caller_stack: None,
        cheap_helper: false,
        requested: false,
    };
    const MODULE: ModuleLedger = ModuleLedger {
        growth: 0,
        limit: MAX_MODULE_GROWTH,
        reserve_growth: 0,
        reserve_sites: 0,
        limits: InlineLimits {
            callee_blocks: MAX_BLOCKS,
            callee_instructions: MAX_INSTS,
            caller_calls: MAX_CALLS,
            caller_growth: MAX_GROWTH,
        },
    };

    fn verdict(site: SiteCost, caller: CallerLedger, module: ModuleLedger) -> Verdict {
        budget_verdict(&site, &caller, &module, false)
    }

    #[test]
    fn a_site_within_every_budget_inlines_from_the_ordinary_budget() {
        let caller = CallerLedger::default();
        assert_eq!(
            verdict(SITE, caller, MODULE),
            Verdict::Inline { reserve: false }
        );
        let (mut caller, mut module) = (caller, MODULE);
        charge(&SITE, &mut caller, &mut module, false);
        assert_eq!(
            caller,
            CallerLedger {
                growth: 20,
                calls: 1,
                stack: 16
            }
        );
        assert_eq!((module.growth, module.reserve_growth), (20, 0));
    }

    #[test]
    fn each_budget_names_itself_at_its_boundary() {
        let fits = CallerLedger::default();
        let cases = [
            (
                SiteCost {
                    recursive_caller_stack: Some(RECURSIVE_CALLER_STACK - 16),
                    ..SITE
                },
                fits,
                MODULE,
                None,
            ),
            (
                SiteCost {
                    recursive_caller_stack: Some(RECURSIVE_CALLER_STACK - 15),
                    ..SITE
                },
                fits,
                MODULE,
                Some("recursive_caller_stack_budget"),
            ),
            (
                SITE,
                CallerLedger {
                    calls: MAX_CALLS,
                    ..fits
                },
                MODULE,
                Some("caller_call_count_budget"),
            ),
            (
                SITE,
                CallerLedger {
                    growth: MAX_GROWTH - 20,
                    ..fits
                },
                MODULE,
                None,
            ),
            (
                SITE,
                CallerLedger {
                    growth: MAX_GROWTH - 19,
                    ..fits
                },
                MODULE,
                Some("caller_instruction_growth_budget"),
            ),
            (
                SITE,
                fits,
                ModuleLedger {
                    growth: MAX_MODULE_GROWTH - 19,
                    ..MODULE
                },
                Some("module_instruction_growth_budget"),
            ),
            (
                SITE,
                CallerLedger {
                    stack: HARD_STACK - 15,
                    ..fits
                },
                MODULE,
                Some("caller_stack_growth_budget"),
            ),
        ];
        for (site, caller, module, expected) in cases {
            let expected = expected.map_or(Verdict::Inline { reserve: false }, Verdict::Reject);
            assert_eq!(
                verdict(site, caller, module),
                expected,
                "{site:?} {caller:?} {module:?}"
            );
        }
    }

    #[test]
    fn the_recursive_stack_cap_ignores_stackless_callees_and_acyclic_callers() {
        let full = Some(RECURSIVE_CALLER_STACK);
        for site in [
            SiteCost {
                stack: 0,
                recursive_caller_stack: full,
                ..SITE
            },
            SiteCost {
                recursive_caller_stack: None,
                ..SITE
            },
        ] {
            assert_eq!(
                verdict(site, CallerLedger::default(), MODULE),
                Verdict::Inline { reserve: false }
            );
        }
    }

    #[test]
    fn a_callee_no_larger_than_its_call_ignores_the_call_count() {
        let caller = CallerLedger {
            calls: MAX_CALLS,
            ..CallerLedger::default()
        };
        let small = SiteCost {
            insts: CALL_SITE_COST + SITE.operands,
            ..SITE
        };
        assert!(!small.counts_as_call());
        assert_eq!(
            verdict(small, caller, MODULE),
            Verdict::Inline { reserve: false }
        );
        let mut charged = CallerLedger::default();
        charge(&small, &mut charged, &mut { MODULE }, false);
        assert_eq!(charged.calls, 0);
        let large = SiteCost {
            insts: small.insts + 1,
            ..SITE
        };
        assert_eq!(
            verdict(large, caller, MODULE),
            Verdict::Reject("caller_call_count_budget")
        );
    }

    #[test]
    fn a_site_no_larger_than_its_call_skips_and_spends_no_growth_budget() {
        let free = SiteCost {
            insts: CALL_SITE_COST + SITE.operands,
            ..SITE
        };
        let caller = CallerLedger {
            growth: MAX_GROWTH,
            calls: MAX_CALLS,
            stack: 0,
        };
        let module = ModuleLedger {
            growth: MAX_MODULE_GROWTH,
            ..MODULE
        };
        assert_eq!(
            verdict(free, caller, module),
            Verdict::Inline { reserve: false }
        );
        let (mut charged, mut spent) = (caller, module);
        charge(&free, &mut charged, &mut spent, false);
        assert_eq!(
            charged,
            CallerLedger {
                stack: 16,
                ..caller
            }
        );
        assert_eq!(spent, module);
        // Stack still applies.
        let deep = CallerLedger {
            stack: HARD_STACK,
            ..caller
        };
        assert_eq!(
            verdict(free, deep, module),
            Verdict::Reject("caller_stack_growth_budget")
        );
    }

    #[test]
    fn an_alwaysinline_site_skips_only_the_module_budget() {
        let requested = SiteCost {
            requested: true,
            ..SITE
        };
        let module = ModuleLedger {
            growth: MAX_MODULE_GROWTH,
            ..MODULE
        };
        let caller = CallerLedger::default();
        assert_eq!(
            verdict(requested, caller, module),
            Verdict::Inline { reserve: false }
        );
        let (mut charged, mut spent) = (caller, module);
        charge(&requested, &mut charged, &mut spent, false);
        assert_eq!(charged.growth, 20);
        assert_eq!(spent, module);
        let full = CallerLedger {
            growth: MAX_GROWTH,
            ..caller
        };
        assert_eq!(
            verdict(requested, full, module),
            Verdict::Reject("caller_instruction_growth_budget")
        );
    }

    #[test]
    fn a_cheap_helper_denied_only_by_module_growth_retries_from_the_reserve() {
        let cheap = SiteCost {
            cheap_helper: true,
            ..SITE
        };
        let full = ModuleLedger {
            growth: MAX_MODULE_GROWTH,
            ..MODULE
        };
        let caller = CallerLedger::default();
        assert_eq!(verdict(cheap, caller, full), Verdict::Defer);
        assert_eq!(
            budget_verdict(&cheap, &caller, &full, true),
            Verdict::Inline { reserve: true }
        );
        let (mut charged, mut module) = (caller, full);
        charge(&cheap, &mut charged, &mut module, true);
        assert_eq!(charged.growth, 20);
        assert_eq!(
            (module.growth, module.reserve_growth, module.reserve_sites),
            (MAX_MODULE_GROWTH, 20, 1)
        );
        // An ordinary callee, or a reserve without room, gets the module reason.
        let denied = Verdict::Reject("module_instruction_growth_budget");
        assert_eq!(verdict(SITE, caller, full), denied);
        assert_eq!(budget_verdict(&SITE, &caller, &full, true), denied);
        for spent in [
            ModuleLedger {
                reserve_growth: CHEAP_MODULE_GROWTH - 19,
                ..full
            },
            ModuleLedger {
                reserve_sites: CHEAP_MODULE_SITES,
                ..full
            },
        ] {
            assert_eq!(budget_verdict(&cheap, &caller, &spent, true), denied);
        }
    }

    #[test]
    fn the_reserve_does_not_lift_caller_budgets() {
        let cheap = SiteCost {
            cheap_helper: true,
            ..SITE
        };
        let full = ModuleLedger {
            growth: MAX_MODULE_GROWTH,
            ..MODULE
        };
        let caller = CallerLedger {
            growth: MAX_GROWTH,
            ..CallerLedger::default()
        };
        let denied = Verdict::Reject("caller_instruction_growth_budget");
        assert_eq!(verdict(cheap, caller, full), denied);
        assert_eq!(budget_verdict(&cheap, &caller, &full, true), denied);
    }
}

/// Bounded emission estimate, not an object-size promise. Single-use private
/// bodies can disappear; duplicated bodies get only a small call-site allowance.
pub(super) fn size_site_fits(
    f: &Function,
    target: crate::VectorTarget,
    removable: bool,
    constant_arg: bool,
) -> bool {
    if removable || (target == crate::VectorTarget::X86Sse2 && tiny_memory_leaf(f)) {
        return true;
    }
    let framed_leaf = target == crate::VectorTarget::X86Sse2
        && f.attrs.frame_pointer
        && !f.attrs.cold
        && (f.is_program_private() || f.attrs.noninterposable || f.attrs.no_semantic_interposition)
        && at_most(f.layout_insts(), 48)
        && readonly_leaf_with_slots(f, true);
    if !(f.attrs.inlinehint || constant_arg || framed_leaf) {
        return false;
    }
    let limit = match target {
        crate::VectorTarget::Aarch64Neon if small_sret_leaf(f) => 28,
        crate::VectorTarget::Aarch64Neon => 20,
        // Private read-only leaves can eliminate the call, frame and ABI
        // argument moves. Their bounded CFG and ordinary budgets still apply.
        crate::VectorTarget::X86Sse2 if framed_leaf => 224,
        // These hinted private helpers always pay for an out-of-line frame.
        // Keep the wider allowance confined to builds that require that frame.
        crate::VectorTarget::X86Sse2
            if f.is_program_private() && f.attrs.inlinehint && f.attrs.frame_pointer =>
        {
            144
        }
        crate::VectorTarget::X86Sse2 => 32,
        crate::VectorTarget::Portable => return true,
    };
    target_bytes(f, target).is_some_and(|bytes| bytes <= limit)
}

/// A small integer leaf can expose stack values to promotion once its local
/// loads and stores appear in the caller. A literal parameter also gives
/// cleanup a chance to fold its integer operations at the call site.
pub(super) fn size_promotes_stack_arguments(caller: &Function, call: Inst, f: &Function) -> bool {
    if caller.attrs.preserve_memory_faults
        || !f.is_program_private()
        || f.num_blocks() != 1
        || f.num_stack_slots() != 0
        || f.sig.params.len() > 6
        || f.sig.params.iter().any(|p| !plain_word_or_pointer(p))
        || f.sig
            .returns
            .iter()
            .any(|p| !plain_word_or_pointer(p) || p.ty == Type::Ptr)
        || !at_most(code_insts(f), 12)
    {
        return false;
    }
    let Some(entry) = f.entry_block() else {
        return false;
    };
    let InstData::Call { args, .. } = caller.inst_data(call) else {
        return false;
    };
    let mut slots = Vec::new();
    let parameters = f.block_params(entry).iter().zip(args).zip(&f.sig.params);
    for ((&inner, &outer), _) in parameters.filter(|(_, param)| param.ty == Type::Ptr) {
        let ValueDef::Result(def, _) = caller.value_def(caller.resolve(outer)) else {
            return false;
        };
        let InstData::StackAddr { slot } = *caller.inst_data(def) else {
            return false;
        };
        if slots.iter().any(|&(_, prior)| prior == slot) {
            return false;
        }
        slots.push((inner, slot));
    }
    if slots.is_empty() {
        return false;
    }
    let mut accesses = 0;
    for inst in code_insts(f) {
        let data = f.inst_data(inst);
        let (address, ty, flags) = match data {
            InstData::Load { addr, ty, flags } => (*addr, *ty, flags),
            InstData::Store { addr, value, flags } => (*addr, f.value_type(*value), flags),
            InstData::Iconst { .. } | InstData::Return { .. } => continue,
            InstData::Binary {
                op:
                    BinaryOp::Iadd
                    | BinaryOp::Isub
                    | BinaryOp::Imul
                    | BinaryOp::And
                    | BinaryOp::Or
                    | BinaryOp::Xor
                    | BinaryOp::Shl
                    | BinaryOp::Ushr
                    | BinaryOp::Sshr,
                args,
            } if f.value_type(args[0]).is_int() => continue,
            _ => return false,
        };
        let Some(&(_, slot)) = slots
            .iter()
            .find(|&&(value, _)| f.resolve(address) == value)
        else {
            return false;
        };
        let slot = caller.stack_slot(slot);
        if flags.volatile
            || !ty.is_int()
            || ty.bytes() != Some(slot.size)
            || flags.align > slot.align
        {
            return false;
        }
        accesses += 1;
    }
    accesses >= 2
}

/// Repeatedly inlining a scalar-to-memory call wrapper duplicates its stack
/// store and nested call. The nested call still needs the temporary's address.
pub(super) fn size_keeps_stack_argument_wrapper(f: &Function) -> bool {
    let Some(entry) = f.entry_block() else {
        return false;
    };
    if !f.is_program_private() || f.num_blocks() != 1 || f.num_stack_slots() != 1 {
        return false;
    }
    let [address, store, length, call, ret] = f.block_insts(entry) else {
        return false;
    };
    let (
        InstData::StackAddr { slot },
        InstData::Store { addr, value, flags },
        InstData::Iconst { imm, .. },
        InstData::Call { args, .. },
        InstData::Return { .. },
    ) = (
        f.inst_data(*address),
        f.inst_data(*store),
        f.inst_data(*length),
        f.inst_data(*call),
        f.inst_data(*ret),
    )
    else {
        return false;
    };
    let pointer = f.first_result(*address);
    let length = f.first_result(*length);
    f.resolve(*addr) == pointer
        && !flags.volatile
        && f.block_params(entry).contains(&f.resolve(*value))
        && *imm == i64::from(f.stack_slot(*slot).size)
        && args.iter().any(|&arg| f.resolve(arg) == pointer)
        && args.iter().any(|&arg| f.resolve(arg) == length)
}

/// Inlining short aggregate producers can remove the result address and
/// transport of both words.
fn small_sret_leaf(f: &Function) -> bool {
    f.is_program_private()
        && f.attrs.inlinehint
        && f.num_blocks() == 1
        && (f.sig.returns.len() == 2
            || f.sig.params.first().is_some_and(
                |param| matches!(&param.purpose, Purpose::Sret(layout) if layout.size() <= 16),
            ))
        && !f.layout_insts().any(|(_, i)| {
            matches!(
                f.inst_data(i),
                InstData::Call { .. } | InstData::CallIndirect { .. }
            )
        })
}

/// A private load or store wrapper costs at least as much as its access.
fn tiny_memory_leaf(f: &Function) -> bool {
    let Some(entry) = f.entry_block() else {
        return false;
    };
    if !f.is_program_private() || f.num_blocks() != 1 || f.attrs.frame_pointer {
        return false;
    }
    let [access, ret] = f.block_insts(entry) else {
        return false;
    };
    let InstData::Return { args } = f.inst_data(*ret) else {
        return false;
    };
    let [pointer, tail @ ..] = f.sig.params.as_slice() else {
        return false;
    };
    if pointer.ty != Type::Ptr || pointer.purpose != Purpose::Normal {
        return false;
    }
    let params = f.block_params(entry);
    match (
        f.inst_data(*access),
        tail,
        f.sig.returns.as_slice(),
        args.as_slice(),
    ) {
        (InstData::Load { ty, addr, flags }, [], [result], [value]) => {
            plain_word_or_pointer(result)
                && *ty == result.ty
                && !flags.volatile
                && f.resolve(*addr) == params[0]
                && f.resolve(*value) == f.first_result(*access)
        }
        (InstData::Store { addr, value, flags }, [input], [], []) => {
            plain_word_or_pointer(input)
                && !flags.volatile
                && f.resolve(*addr) == params[0]
                && f.resolve(*value) == params[1]
        }
        _ => false,
    }
}

/// A register-only wrapper that must create its own frame and make a normal
/// call. Its caller can set up the nested call directly without a second frame.
pub(super) fn framed_call_forwarder(f: &Function) -> bool {
    if !f.attrs.frame_pointer
        || !f.attrs.no_sibling_calls
        || f.attrs.cold
        || f.blocks().take(2).count() != 1
    {
        return false;
    }
    let register_signature = |sig: &keel_ir::Signature| {
        sig.cc == CallConv::C
            && !sig.variadic
            && !sig.returns_twice
            && sig.params.len() <= 6
            && sig.returns.len() <= 1
            && sig
                .params
                .iter()
                .chain(&sig.returns)
                .all(plain_word_or_pointer)
    };
    if !register_signature(&f.sig) {
        return framed_word_result_forwarder(f);
    }
    let mut forwarded_call = None;
    for inst in code_insts(f).take(9) {
        match f.inst_data(inst) {
            InstData::Iconst { .. } | InstData::SymbolAddr { .. } => {}
            InstData::Call { func, .. }
                if forwarded_call.is_none() && register_signature(&f.callee(*func).sig) =>
            {
                forwarded_call = Some(inst);
            }
            InstData::Return { args } => {
                return forwarded_call.is_some_and(|call| {
                    args.iter()
                        .map(|&v| f.resolve(v))
                        .eq(f.inst_results(call).iter().copied())
                }) && target_bytes(f, crate::VectorTarget::X86Sse2)
                    .is_some_and(|bytes| bytes <= 32);
            }
            _ => return false,
        }
    }
    false
}

/// A one-word aggregate return can use a local result slot for the nested
/// call. This form only reloads that word and passes it to its own caller.
fn framed_word_result_forwarder(f: &Function) -> bool {
    let has_word_result = |sig: &keel_ir::Signature| {
        let [first, args @ ..] = sig.params.as_slice() else {
            return false;
        };
        sig.cc == CallConv::C
            && !sig.variadic
            && !sig.returns_twice
            && sig.returns.is_empty()
            && matches!(&first.purpose, Purpose::Sret(layout) if layout.size() == 8)
            && args.len() <= 5
            && args.iter().all(plain_word_or_pointer)
    };
    if !has_word_result(&f.sig) {
        return false;
    }
    let code = code_insts(f).take(10).collect::<Vec<_>>();
    let Some((prefix, &[call, load, store, ret])) = code.split_last_chunk::<4>() else {
        return false;
    };
    let Some((&address, setup)) = prefix.split_first() else {
        return false;
    };
    let InstData::StackAddr { slot } = *f.inst_data(address) else {
        return false;
    };
    if f.stack_slot(slot).size != 8
        || setup.iter().any(|&i| {
            !matches!(
                f.inst_data(i),
                InstData::Iconst { .. } | InstData::SymbolAddr { .. }
            )
        })
    {
        return false;
    }
    let (
        InstData::Call { func, args },
        InstData::Load {
            ty: Type::I64,
            addr,
            flags,
        },
        InstData::Store {
            addr: output,
            value,
            flags: written,
        },
        InstData::Return { .. },
    ) = (
        f.inst_data(call),
        f.inst_data(load),
        f.inst_data(store),
        f.inst_data(ret),
    )
    else {
        return false;
    };
    let temp = f.first_result(address);
    let nested = &f.callee(*func).sig;
    has_word_result(nested)
        && nested.params[0].purpose == f.sig.params[0].purpose
        && args.first().is_some_and(|&a| f.resolve(a) == temp)
        && f.resolve(*addr) == temp
        && !flags.volatile
        && !written.volatile
        && f.resolve(*value) == f.first_result(load)
        && f.resolve(*output) == f.block_params(f.entry_block().unwrap())[0]
        && target_bytes(f, crate::VectorTarget::X86Sse2).is_some_and(|bytes| bytes <= 48)
}

fn target_bytes(f: &Function, target: crate::VectorTarget) -> Option<usize> {
    use crate::VectorTarget;
    let arm = match target {
        VectorTarget::Aarch64Neon => true,
        VectorTarget::X86Sse2 => false,
        _ => return None,
    };
    let mut bytes = 0usize;
    let mut x86_immediates = FxHashMap::default();
    for (count, inst) in code_insts(f).enumerate() {
        if count >= 128 {
            return None;
        }
        let data = f.inst_data(inst);
        if !arm {
            let mut immediate = match *data {
                InstData::Binary {
                    op:
                        BinaryOp::Iadd | BinaryOp::Isub | BinaryOp::And | BinaryOp::Or | BinaryOp::Xor,
                    args,
                }
                | InstData::Icmp { args, .. } => Some(f.resolve(args[1])),
                _ => None,
            };
            data.for_each_operand(|operand| {
                let value = f.resolve(operand);
                if let ValueDef::Result(def, _) = f.value_def(value)
                    && let InstData::Iconst {
                        ty: Type::I32 | Type::I64,
                        imm,
                    } = f.inst_data(def)
                    && i8::try_from(*imm).is_ok()
                {
                    // The usual six-byte instruction allowance includes an
                    // imm8. A register use still needs the constant's own bytes.
                    let folded = Some(value) == immediate;
                    if folded {
                        immediate = None;
                    }
                    x86_immediates
                        .entry(value)
                        .and_modify(|all| *all &= folded)
                        .or_insert(folded);
                }
            });
        }
        bytes += match data {
            InstData::InlineAsm { asm, .. } if !arm && asm.is_empty_memory_barrier() => {
                // An empty compiler barrier stays in the clone and emits no bytes.
                0
            }
            InstData::InlineAsm { asm, .. } if !arm && asm.x86_memory_bit_test().is_some() => {
                // Budget for the test, scratch input moves and a materialized flag.
                24
            }
            InstData::InlineAsm { asm, .. } if !arm && asm.x86_memory_subtract_test().is_some() => {
                // Include staging the memory address and preserving live registers.
                32
            }
            InstData::InlineAsm { .. } | InstData::Intrinsic { .. } => return None,
            InstData::Iconst { imm, ty } if arm => {
                let bits = if *ty == keel_ir::Type::I64 { 64 } else { 32 };
                let words = bits / 16;
                let nonzero = (0..words)
                    .filter(|i| ((*imm as u64 >> (16 * i)) & 65535) != 0)
                    .count();
                let nonones = (0..words)
                    .filter(|i| ((*imm as u64 >> (16 * i)) & 65535) != 65535)
                    .count();
                4 * nonzero.min(nonones).max(1)
            }
            InstData::Iconst { .. } => 10,
            InstData::Call { .. } | InstData::CallIndirect { .. } => {
                if arm {
                    4
                } else {
                    5
                }
            }
            InstData::Return { .. } => {
                if arm {
                    4
                } else {
                    1
                }
            }
            _ => {
                if arm {
                    4
                } else {
                    6
                }
            }
        };
    }
    Some(bytes - 10 * x86_immediates.values().filter(|&&folded| folded).count())
}

#[cfg(test)]
mod byte_tests {
    use super::*;
    #[test]
    fn x86_costs_the_known_bit_test_and_keeps_unknown_assembly_unpriced() {
        let source = r#"func @flag(ptr, i64) -> i8 inlinehint frame_pointer local {
block0(v0: ptr, v1: i64):
    v2 = asm "btq %2,%1", "=@ccb,m,rI,~{memory}"(v0, v1) -> i8
    return v2
}"#;
        for (body, expected) in [
            (source.to_owned(), true),
            (source.replace("btq %2,%1", "btsq %2,%1"), false),
            (source.replace("~{memory}", "~{rax}"), false),
        ] {
            let module = keel_ir::parse(&body).unwrap();
            assert_eq!(
                size_site_fits(
                    &module.functions[0],
                    crate::VectorTarget::X86Sse2,
                    false,
                    false
                ),
                expected
            );
        }
    }

    #[test]
    fn x86_costs_a_single_memory_subtraction_with_a_zero_flag_result() {
        let source = r#"func @sub(ptr, i32) -> i8 inlinehint frame_pointer local {
block0(v0: ptr, v1: i32):
    v2 = asm "subl %2, %1\n/* output condition code e*/", "=@cce,mreadwrite,re,~{memory}"(v0, v1) -> i8
    return v2
}"#;
        for (body, expected) in [
            (source.to_owned(), true),
            (source.replace("subl %2, %1", "subl %2, %1; nop"), false),
            (source.replace("=@cce", "=@ccb"), false),
        ] {
            let module = keel_ir::parse(&body).unwrap();
            assert_eq!(
                target_bytes(&module.functions[0], crate::VectorTarget::X86Sse2).is_some(),
                expected
            );
        }
    }

    #[test]
    fn wide_constants_have_target_specific_costs() {
        let module = keel_ir::parse(
            "func @f() -> i64 {\nblock0:\n v0=iconst.i64 1311768467463790320\n return v0\n }",
        )
        .unwrap();
        let f = &module.functions[0];
        assert_eq!(target_bytes(f, crate::VectorTarget::Aarch64Neon), Some(20));
        assert_eq!(target_bytes(f, crate::VectorTarget::X86Sse2), Some(11));
        assert_eq!(target_bytes(f, crate::VectorTarget::Portable), None);
    }
    #[test]
    fn x86_short_immediates_do_not_need_a_separate_move() {
        let source = "func @test(ptr byval [1 x i64]) -> i32 cc(c) {
block0(v0: ptr):
 v1 = load.i64 v0
 v2 = iconst.i64 -97
 v3 = and v1, v2
 v4 = iconst.i64 0
 v5 = icmp.eq v3, v4
 v6 = uext.i32 v5
 return v6
}";
        let target = crate::VectorTarget::X86Sse2;
        let module = keel_ir::parse(source).unwrap();
        assert!(size_site_fits(&module.functions[0], target, false, true));
        let register_use = source.replace("v3 = and v1, v2", "v3 = and v2, v1");
        let module = keel_ir::parse(&register_use).unwrap();
        assert!(!size_site_fits(&module.functions[0], target, false, true));
    }
    #[test]
    fn removable_body_does_not_need_a_byte_allowance() {
        let module = keel_ir::parse("func @f() {\nblock0:\n return\n}").unwrap();
        assert!(size_site_fits(
            &module.functions[0],
            crate::VectorTarget::Aarch64Neon,
            true,
            false,
        ));
    }
    #[test]
    fn x86_empty_compiler_barrier_emits_no_bytes() {
        let source = "func @f() {
block0:
    asm \"\", \"~{memory}\"()
    return
}";
        let target = crate::VectorTarget::X86Sse2;
        let module = keel_ir::parse(source).unwrap();
        assert_eq!(target_bytes(&module.functions[0], target), Some(1));
        let opaque = keel_ir::parse(&source.replace("asm \"\"", "asm \"nop\"")).unwrap();
        assert_eq!(target_bytes(&opaque.functions[0], target), None);
    }
    #[test]
    fn x86_framed_local_inline_hints_get_more_room() {
        let source = "func @f(i64, i64) -> i64 cc(c) inlinehint frame_pointer local {
block0(v0: i64, v1: i64):
    v2 = iadd v0, v1
    v3 = xor v2, v1
    v4 = isub v3, v0
    v5 = and v4, v1
    v6 = or v5, v0
    v7 = iadd v6, v1
    return v7
}";
        let target = crate::VectorTarget::X86Sse2;
        let module = keel_ir::parse(source).unwrap();
        assert!(size_site_fits(&module.functions[0], target, false, false));
        for attribute in [" inlinehint", " frame_pointer", " local"] {
            let module = keel_ir::parse(&source.replace(attribute, "")).unwrap();
            assert!(!size_site_fits(&module.functions[0], target, false, true));
        }
    }

    #[test]
    fn x86_size_admits_bound_framed_readonly_leaves_without_a_hint() {
        let source = "func @f(ptr, i64) -> i64 cc(c) frame_pointer local {
block0(v0: ptr, v1: i64):
    v2 = ptradd v0, v1
    v3 = load.i64 v2
    return v3
}";
        let target = crate::VectorTarget::X86Sse2;
        let module = keel_ir::parse(source).unwrap();
        assert!(size_site_fits(&module.functions[0], target, false, false));
        for source in [
            source.replace(" frame_pointer", ""),
            source.replace(" local", ""),
            source.replace("    return v3", "    store v3, v2\n    return v3"),
        ] {
            let module = keel_ir::parse(&source).unwrap();
            assert!(!size_site_fits(&module.functions[0], target, false, false));
        }
        assert!(!size_site_fits(
            &module.functions[0],
            crate::VectorTarget::Aarch64Neon,
            false,
            false,
        ));
    }

    #[test]
    fn negative_constant_uses_movn_allowance() {
        let module =
            keel_ir::parse("func @f() -> i64 {\nblock0:\n v0=iconst.i64 -1\n return v0\n }")
                .unwrap();
        assert_eq!(
            target_bytes(&module.functions[0], crate::VectorTarget::Aarch64Neon),
            Some(8)
        );
    }
}
