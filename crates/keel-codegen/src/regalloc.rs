//! Linear-scan register allocation, after Poletto & Sarkar, "Linear Scan
//! Register Allocation" (TOPLAS 1999).
//!
//! Graph colouring builds a full interference graph and is slow to run;
//! linear scan gets most of the quality in one pass over sorted intervals.
//! It works in four steps:
//!
//! 1. **Linearize.** Put the reachable blocks in reverse postorder (each
//!    block after its dominator, so definitions come before uses) and number
//!    every program point. Full visits shallower-loop successors first during
//!    DFS so deeper-loop successors tend to fall through in reverse postorder. That order is also the order the code is emitted
//!    in.
//! 2. **Liveness.** A backward dataflow over blocks finds which values are
//!    live on entry to and exit from each block.
//! 3. **Intervals.** Each value gets an interval: the ranges of program
//!    points where it is live. Within a block that is one range, from the
//!    block's start (if the value is live in) or its definition, to the
//!    block's end (if live out) or its last use; the ranges of consecutive
//!    blocks join up. In a loop, a value used at the top of the body is
//!    still needed on the next trip round, so it is live out of the latch
//!    at the bottom, and the interval covers the whole loop.
//!
//!    Between ranges are *lifetime holes*, where the value is not live
//!    because the blocks laid out there do not need it: a value defined in
//!    one `case` of a big `switch` and used in a tail block far below is not
//!    live in the cases in between. Another value may use its register
//!    there. (The first version used a single range from the first point to
//!    the last, which made such values block a register through every case
//!    in between.)
//! 4. **Scan.** Walk the intervals by start point, keeping the *active*
//!    ones (live at the current point, holding a register) and the
//!    *inactive* ones (holding a register, but in a hole). An inactive
//!    interval's register is free for a new interval that fits in the hole,
//!    that is, that does not intersect it. When no register is free, Fast
//!    spills whichever interval ends furthest away: it would hold its
//!    register the longest, so evicting it helps the most intervals that
//!    come after. Full spills the interval with the fewest loop-weighted uses
//!    per live program point, so a value used in a loop keeps its register
//!    over one that is only live across it; ties go to the furthest end.
//!    This is the scan of Wimmer & Franz, "Linear Scan Register Allocation
//!    on SSA Form" (CGO 2010), without its interval splitting.
//!
//! The default Fast and Full tiers use one location per value. [`AllocationEdits`]
//! also supports per-instruction locations and transfers for splitting allocators.
//! A spilled scalar lives in an 8-byte stack slot, a vector in 16 bytes, for
//! its whole life. There is no interval splitting, so a value spilled anywhere is spilled
//! everywhere. Compact prefers noninterfering copy partners' spill homes and
//! searches lifetime holes with bounded work. Other tiers use contiguous spill spans.
//!
//! Integers and pointers go in general-purpose registers, floats and vectors
//! in SIMD/FP registers: two register classes that never interfere. One scan
//! handles both; each interval only competes for registers of its class.
//!
//! An `i128` is two 64-bit halves, each with its own interval over the same
//! range, so each half gets its own register or spill slot.
//!
//! # Program points
//!
//! Every instruction gets two points: it reads its operands at the even
//! point `2k` and writes its results at the odd point `2k + 1`. An operand
//! whose last use is this instruction has ended by the time the result
//! starts, so the result may take the same register (`add x9, x9, x10`).
//! The code generator must therefore read every operand before it writes
//! the destination.
//!
//! A block's parameters are defined at its own header point, before its
//! first instruction. Block-call arguments are operands of the terminator,
//! so they are read at the end of the predecessor. A value live out of a
//! block is extended to the terminator's write point, past the copies onto
//! the edge. An `invoke` copies the arguments of both edges after its call,
//! so they extend to its write point as well.
//!
//! # Calls
//!
//! A call clobbers the caller-saved registers. An interval that is live
//! across one (live just before it and just after it) may only take a
//! callee-saved register, or be spilled. Vectors always spill across calls:
//! neither supported ABI preserves a full 128-bit SIMD register.
//! A value with a hole where the call is does not cross it. The call's arguments end at the
//! call and its result starts after it, so neither counts as crossing it.
//! An argument on an edge of an `invoke` does cross the call.
//!
//! A call that returns twice, like `setjmp`, returns the second time from
//! a `longjmp` made later, possibly from code where a value live across
//! the call is not live, whose register or slot another value may have
//! taken. `longjmp` restores the callee-saved registers, but not what
//! happened to a spill slot in between. So a value live across such a call
//! keeps its location for the whole function.

use keel_ir::dominators::ControlFlowGraph;
#[cfg(test)]
use keel_ir::dominators::DominatorTree;
#[cfg(feature = "experimental-regalloc")]
mod local;
mod program;
mod remat;
#[cfg(feature = "experimental-regalloc")]
pub use remat::RematerializingAllocator;
pub(crate) use remat::{RematRecipe, remat_recipe};
pub(crate) mod call_site;
mod loop_cache;
pub(crate) use loop_cache::opaque_sequence;
#[cfg(feature = "experimental-regalloc")]
mod loop_region;
pub(crate) mod occupancy;
mod region;
#[cfg(feature = "experimental-regalloc")]
mod split;
mod weighted;
pub use program::*;

use keel_ir::{Block, EntityRef, Function, InstData, Type, Value, ValueDef};

/// A physical register or eight-byte frame slot at an allocation boundary.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub enum Loc {
    /// A general-purpose register, by number (`x9` is `Reg(9)`).
    Reg(u8),
    /// A SIMD/FP register, by number (`d19` is `FReg(19)`).
    FReg(u8),
    /// A spill slot, by index; the code generator decides the offset.
    Stack(u32),
    /// Immutable scalar recipe, computed at each read instead of stored.
    /// Valid only for the recipe's own value; never a copy destination.
    Remat(Value),
}

/// The registers the allocator may hand out.
#[derive(Copy, Clone, Debug)]
pub struct Pools<'a> {
    /// Clobbered by calls. Preferred for values not live across a call:
    /// they cost nothing to use.
    pub caller_saved: &'a [u8],
    /// Preserved by calls, but a function that writes one must save and
    /// restore it.
    pub callee_saved: &'a [u8],
    /// The same for floats, in the SIMD/FP registers.
    pub float_caller_saved: &'a [u8],
    pub float_callee_saved: &'a [u8],
}

impl Pools<'_> {
    pub(crate) fn assert_subset_of(&self, registers: &Pools<'_>) {
        let subset = |pool: &[u8], available: &[u8]| pool.iter().all(|r| available.contains(r));
        assert!(
            subset(self.caller_saved, registers.caller_saved)
                && subset(self.callee_saved, registers.callee_saved)
                && subset(self.float_caller_saved, registers.float_caller_saved)
                && subset(self.float_callee_saved, registers.float_callee_saved),
            "register pools must be subsets of REGISTERS"
        );
    }
}

#[derive(Debug)]
pub struct Allocation {
    pub edits: AllocationEdits,
    /// The reachable blocks in the order the intervals were numbered, which
    /// is also the order they must be emitted in.
    pub order: Vec<Block>,
    /// Default locations, overridden at selected instruction boundaries by `edits`.
    /// By half (0, or 1 for the high half of an `i128`), then value index.
    /// `None` for values with no interval: those defined in unreachable
    /// code, and aliases.
    pub locs: [Vec<Option<Loc>>; 2],
    /// Number of 8-byte spill units the frame needs; each vector uses two.
    pub spill_slots: u32,
    /// The callee-saved registers handed out, sorted, which the prologue
    /// must save.
    pub callee_saved_used: Vec<u8>,
    pub float_callee_saved_used: Vec<u8>,
}

impl Allocation {
    /// The fallback location of `value`, before instruction overrides. Emitters
    /// use [`Self::operand_loc`] for instruction inputs/results. Resolve through
    /// [`Function::resolve`] first.
    pub fn loc(&self, value: Value) -> Option<Loc> {
        self.locs[0][value.index()]
    }

    /// The fallback location of the high half of `i128` value `value`.
    pub fn hi_loc(&self, value: Value) -> Option<Loc> {
        self.locs[1][value.index()]
    }
}

/// Replaceable allocation over selected lowering sequences. Assignments may
/// change at each instruction; explicit transfers preserve values between them.
/// Registers outside the input pools remain reserved by lowering. Constraints
/// must be satisfied or compilation rejects the allocation before emission.
/// Implementations must preserve live values across every `input.is_call`
/// clobber, including intrinsic SIMD clobbers without a machine CALL (VZEROALL,
/// XRSTOR64). Structural allocation validation does not prove plug-in liveness.
pub trait RegisterAllocator {
    fn name(&self) -> &'static str;
    fn allocate(&self, input: &AllocationInput<'_>) -> Allocation;

    /// Opt into target-managed caller-save allocation. AArch64 may then offer
    /// x0-x7 to the built-in caller-save implementation for the returned base
    /// tier, rather than calling `allocate`. It handles scratch clobbers and
    /// ABI staging. Custom allocators keep their original pools by default.
    fn call_site_base(&self) -> Option<AllocationTier> {
        None
    }

    /// Whether the allocator uses the Bounded tier, including with call-site saves.
    fn uses_bounded_allocation(&self) -> bool {
        self.name() == "bounded" || self.call_site_base() == Some(AllocationTier::Bounded)
    }
}

/// Fast uses conservative contiguous intervals without register affinities.
/// Full preserves lifetime holes and uses selection affinities. Compact adds
/// copy-aware spill homes for size; Bounded adds
/// call-free scalar spill repair to Full. All tiers
/// share sparse CFG liveness, but Fast constructs only scalar endpoints and
/// uses a separate contiguous scan.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AllocationTier {
    Fast,
    /// Experimental block-local cache; keep Fast available as the reference.
    #[cfg(feature = "experimental-regalloc")]
    Local,
    /// Experimental splitting of spilled ranges into available registers.
    #[cfg(feature = "experimental-regalloc")]
    Split,
    /// Experimental Full allocation with repeated-use scalar spill repair.
    #[cfg(feature = "experimental-regalloc")]
    Adaptive,
    /// Full homes with repeated scalar reads cached in bounded call-free windows.
    Bounded,
    #[default]
    Full,
    /// Full registers with copy-aware spill homes and bounded lifetime-hole reuse.
    Compact,
}
impl RegisterAllocator for AllocationTier {
    fn name(&self) -> &'static str {
        match self {
            Self::Fast => "fast",
            #[cfg(feature = "experimental-regalloc")]
            Self::Local => "local",
            #[cfg(feature = "experimental-regalloc")]
            Self::Split => "split",
            #[cfg(feature = "experimental-regalloc")]
            Self::Adaptive => "adaptive",
            Self::Bounded => "bounded",
            Self::Full => "full",
            Self::Compact => "compact",
        }
    }
    fn allocate(&self, input: &AllocationInput<'_>) -> Allocation {
        if *self == Self::Bounded {
            return region::allocate(input);
        }
        #[cfg(feature = "experimental-regalloc")]
        if *self == Self::Split {
            if std::env::var_os("KEEL_BOUNDED_SPLIT").is_some() {
                return region::allocate(input);
            }
            return split::allocate(input);
        }
        #[cfg(feature = "experimental-regalloc")]
        if *self == Self::Adaptive {
            return split::allocate_adaptive(input);
        }
        #[cfg(feature = "experimental-regalloc")]
        if *self == Self::Local {
            return local::allocate(input);
        }
        allocate_input(input, *self)
    }
}

/// Compare whole-value spilling with explicit saves at clobber sites.
/// The base tier retains its spill-home and bounded-repair policies. Vectors,
/// and floats when the ABI has callee-saved FP registers, keep the base tier's
/// call restrictions. Unsupported base tiers delegate directly; this adapter
/// does not change the library default.
#[derive(Debug)]
pub struct CallSiteAllocator {
    pub base: AllocationTier,
}

impl RegisterAllocator for CallSiteAllocator {
    fn name(&self) -> &'static str {
        "call-sites"
    }

    fn allocate(&self, input: &AllocationInput<'_>) -> Allocation {
        self.call_site_base()
            .and_then(|base| call_site::allocate(input, base, false))
            .unwrap_or_else(|| self.base.allocate(input))
    }

    fn call_site_base(&self) -> Option<AllocationTier> {
        matches!(
            self.base,
            AllocationTier::Full | AllocationTier::Compact | AllocationTier::Bounded
        )
        .then_some(self.base)
    }
}

/// Allocates every value in `func`. `is_call` says which instructions
/// clobber the caller-saved registers, `returns_twice` which calls may
/// return again later.
#[cfg(test)]
pub fn allocate(
    func: &Function,
    pools: &Pools,
    is_call: impl Fn(&InstData) -> bool,
    returns_twice: impl Fn(&InstData) -> bool,
) -> Allocation {
    allocate_selected(
        func,
        pools,
        is_call,
        returns_twice,
        &crate::select::Selection::default(),
    )
}

#[cfg(test)]
fn allocate_selected(
    func: &Function,
    pools: &Pools,
    is_call: impl Fn(&InstData) -> bool,
    returns_twice: impl Fn(&InstData) -> bool,
    selection: &crate::select::Selection,
) -> Allocation {
    allocate_tier(
        func,
        pools,
        is_call,
        returns_twice,
        selection,
        AllocationTier::Full,
    )
}

#[cfg(test)]
fn allocate_tier(
    func: &Function,
    pools: &Pools,
    is_call: impl Fn(&InstData) -> bool,
    returns_twice: impl Fn(&InstData) -> bool,
    selection: &crate::select::Selection,
    tier: AllocationTier,
) -> Allocation {
    let input = AllocationInput {
        func,
        pools,
        is_call: &is_call,
        returns_twice: &returns_twice,
        selection,
    };
    allocate_input(&input, tier)
}

fn allocate_input(input: &AllocationInput<'_>, tier: AllocationTier) -> Allocation {
    profiling::scope!("register-allocation", tier.name());
    backend_scope!(Allocation);
    allocate_tier_inner(input, tier)
}

fn allocate_tier_inner(input: &AllocationInput<'_>, tier: AllocationTier) -> Allocation {
    let func = input.func;
    let cfg = ControlFlowGraph::compute(func);
    let (order, weights) = allocation_order(func, &cfg, tier);
    match tier {
        AllocationTier::Bounded => unreachable!("bounded allocation has its own entry point"),
        #[cfg(feature = "experimental-regalloc")]
        AllocationTier::Local | AllocationTier::Split | AllocationTier::Adaptive => {
            unreachable!("experimental allocators have their own entry points")
        }
        AllocationTier::Fast => {
            let intervals = input.fast_intervals(&cfg, &order);
            let mut locs = [vec![None; func.num_values()], vec![None; func.num_values()]];
            let mut spilled = fast_scan(&intervals, input.pools, &mut locs);
            let slots = assign_spill_slots(&mut spilled, &mut locs);
            baseline_allocation(order, locs, slots, input.pools)
        }
        AllocationTier::Full | AllocationTier::Compact => {
            let intervals = input.intervals(&cfg, &order);
            weighted::allocate(
                input,
                order,
                &intervals,
                &weights,
                weighted::ScanOptions {
                    compact_homes: tier == AllocationTier::Compact,
                    ..Default::default()
                },
            )
            .0
        }
    }
}

impl AllocationInput<'_> {
    fn intervals(&self, cfg: &ControlFlowGraph, order: &[Block]) -> Vec<Interval> {
        build_intervals(
            self.func,
            cfg,
            order,
            self.is_call,
            self.returns_twice,
            self.selection,
        )
    }

    fn fast_intervals(&self, cfg: &ControlFlowGraph, order: &[Block]) -> Vec<FastInterval> {
        build_fast_intervals(
            self.func,
            cfg,
            order,
            self.is_call,
            self.returns_twice,
            self.selection,
        )
    }

    fn may_repair_registers(&self) -> bool {
        let f = self.func;
        !f.sig.returns_twice
            && (f.personality.is_none() || self.selection.landing_pad_gprs != 0)
            && f.debug_vars.is_empty()
            && !f.layout_insts().any(|(_, inst)| self.returns_twice(inst))
    }
}

impl Allocation {
    fn has_block_edits(&self, f: &Function, block: Block) -> bool {
        self.edits.block_gpr_reservations.contains_key(&block)
            || f.block_insts(block).iter().any(|&inst| {
                self.edits.instruction_index(inst).is_some()
                    || (0..f.inst_data(inst).branch_dests().len())
                        .any(|edge| !self.edits.edge(inst, edge).is_empty())
            })
    }
}

/// Keep loop exits outside the fallthrough path while retaining a DFS reverse
/// postorder. Fast keeps the original traversal and does not build dominators.
fn allocation_order(
    func: &Function,
    cfg: &ControlFlowGraph,
    tier: AllocationTier,
) -> (Vec<Block>, Vec<u32>) {
    let order = cfg.reverse_postorder(func);
    if !matches!(tier, AllocationTier::Full | AllocationTier::Compact) {
        return (order, Vec::new());
    }
    let weights = weighted::block_weights(func, cfg, &order);
    if order.len() < 3 {
        return (order, weights);
    }
    let mut cold = vec![false; func.num_blocks()];
    for &b in &order {
        cold[b.index()] = func
            .block_insts(b)
            .last()
            .is_some_and(|&i| match func.inst_data(i) {
                InstData::Trap => true,
                InstData::ReturnCall { func: callee, .. } => {
                    let attrs = &func.callee(*callee).attrs;
                    attrs.noreturn || attrs.cold
                }
                _ => false,
            });
    }
    // Propagate only from proven terminal regions; a cycle cannot make
    // itself cold. Reverse RPO traversal visits colder successors first.
    let mut pending: Vec<_> = order.iter().copied().filter(|b| cold[b.index()]).collect();
    while let Some(b) = pending.pop() {
        for &pred in cfg.preds(b) {
            if !cold[pred.index()]
                && !cfg.succs(pred).is_empty()
                && cfg.succs(pred).iter().all(|s| cold[s.index()])
            {
                cold[pred.index()] = true;
                pending.push(pred);
            }
        }
    }
    let preference = |b: Block| (!cold[b.index()], weights[b.index()]);
    let reverse = |block: Block| {
        let succs = cfg.succs(block);
        succs.len() == 2 && preference(succs[0]) > preference(succs[1])
    };
    if !order.iter().copied().any(reverse) {
        return (order, weights);
    }
    let mut result = Vec::with_capacity(order.len());
    let mut visited = vec![false; func.num_blocks()];
    let entry = order[0];
    visited[entry.index()] = true;
    let mut stack = vec![(entry, 0usize)];
    while let Some((block, next)) = stack.last_mut() {
        let succs = cfg.succs(*block);
        if *next == succs.len() {
            result.push(*block);
            stack.pop();
            continue;
        }
        let index = if reverse(*block) {
            succs.len() - 1 - *next
        } else {
            *next
        };
        *next += 1;
        let succ = succs[index];
        if !visited[succ.index()] {
            visited[succ.index()] = true;
            stack.push((succ, 0));
        }
    }
    result.reverse();
    (result, weights)
}

/// Prefer spilling cheap recipes only when the ordinary scan exhausts its
/// registers. Liveness, free-register choices and slot assignment stay shared
/// with the reference tiers; the rematerialization wrapper replaces the homes.
#[cfg(feature = "experimental-regalloc")]
pub(super) fn allocate_tier_remat(
    input: &AllocationInput<'_>,
    tier: AllocationTier,
    eligible: &[bool],
) -> Allocation {
    profiling::scope!("rematerialization-register-allocation", tier.name());
    backend_scope!(Allocation);
    let func = input.func;
    assert_eq!(eligible.len(), func.num_values());
    let cfg = ControlFlowGraph::compute(func);
    let order = cfg.reverse_postorder(func);
    let mut locs = [vec![None; func.num_values()], vec![None; func.num_values()]];
    let priority = |a: Value, b: Value| (!eligible[a.index()]).cmp(&(!eligible[b.index()]));
    let spill_slots = match tier {
        AllocationTier::Fast => {
            let intervals = input.fast_intervals(&cfg, &order);
            let mut spilled =
                fast_scan_with_priority(&intervals, input.pools, &mut locs, |a, b| {
                    priority(a.value, b.value).then_with(|| b.end().cmp(&a.end()))
                });
            assign_spill_slots(&mut spilled, &mut locs)
        }
        AllocationTier::Full => {
            let intervals = input.intervals(&cfg, &order);
            let mut spilled = linear_scan_with_priority(
                &intervals,
                input.pools,
                &mut locs,
                &input.selection.hints,
                |a, b| priority(a.value, b.value).then_with(|| b.end().cmp(&a.end())),
            );
            assign_spill_slots(&mut spilled, &mut locs)
        }
        _ => unreachable!("rematerialization pressure policy supports Fast and Full"),
    };
    baseline_allocation(order, locs, spill_slots, input.pools)
}

fn baseline_allocation(
    order: Vec<Block>,
    locs: [Vec<Option<Loc>>; 2],
    spill_slots: u32,
    pools: &Pools,
) -> Allocation {
    // Visit locations once, without collecting and sorting one entry for every
    // value that happens to use the same callee-saved register.
    let mut integer_used = RegisterMask::default();
    let mut float_used = RegisterMask::default();
    for &loc in locs.iter().flatten().flatten() {
        match loc {
            Loc::Reg(r) => integer_used.insert(r),
            Loc::FReg(r) => float_used.insert(r),
            Loc::Stack(_) | Loc::Remat(_) => {}
        }
    }
    let used = |seen: &RegisterMask, pool: &[u8]| {
        let mut result = RegisterMask::default();
        for &r in pool {
            if seen.contains(r) {
                result.insert(r);
            }
        }
        result.sorted_registers()
    };
    let callee_saved_used = used(&integer_used, pools.callee_saved);
    let float_callee_saved_used = used(&float_used, pools.float_callee_saved);

    Allocation {
        edits: AllocationEdits::default(),
        order,
        locs,
        spill_slots,
        callee_saved_used,
        float_callee_saved_used,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Interval<R = Ranges> {
    value: Value,
    /// 1 for the high half of an `i128`.
    half: usize,
    /// Sorted, disjoint `[from, to]` ranges of points where it is live.
    ranges: R,
    crosses_call: bool,
    preserved_gprs: u64,
    forbidden_gprs: u16,
    /// Whether it needs an FP register rather than a general-purpose one.
    float: bool,
    vector: bool,
    /// Number of adjacent eight-byte units in the spill home.
    spill_units: u32,
}

/// Live ranges of one value. Most values live within one contiguous range,
/// which is stored inline instead of in its own heap allocation.
#[derive(Clone, Debug)]
enum Ranges {
    One((u32, u32)),
    Many(Box<[(u32, u32)]>),
}

impl std::ops::Deref for Ranges {
    type Target = [(u32, u32)];

    fn deref(&self) -> &[(u32, u32)] {
        match self {
            Self::One(range) => std::slice::from_ref(range),
            Self::Many(list) => list,
        }
    }
}

impl From<&[(u32, u32)]> for Ranges {
    fn from(list: &[(u32, u32)]) -> Self {
        match *list {
            [range] => Self::One(range),
            _ => Self::Many(list.into()),
        }
    }
}

#[cfg(test)]
impl From<Vec<(u32, u32)>> for Ranges {
    fn from(list: Vec<(u32, u32)>) -> Self {
        Self::from(&list[..])
    }
}

impl<'a> IntoIterator for &'a Ranges {
    type Item = &'a (u32, u32);
    type IntoIter = std::slice::Iter<'a, (u32, u32)>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl AsRef<[(u32, u32)]> for Ranges {
    fn as_ref(&self) -> &[(u32, u32)] {
        self
    }
}

impl<R: AsRef<[(u32, u32)]>> Interval<R> {
    fn start(&self) -> u32 {
        self.ranges.as_ref()[0].0
    }

    fn end(&self) -> u32 {
        self.ranges.as_ref().last().unwrap().1
    }
}

/// A fixed scratch register cannot hold a live value at either the read
/// or the write point of an instruction that clobbers it.
fn forbidden_gprs(
    ty: Type,
    mut possible: u16,
    points: &[Vec<u32>; 16],
    ranges: &[(u32, u32)],
) -> u16 {
    if possible == 0 || ty.is_float() || ty.is_vector() {
        return 0;
    }
    let mut forbidden = 0;
    while possible != 0 {
        let register = possible.trailing_zeros() as usize;
        possible &= possible - 1;
        let effects = &points[register];
        if ranges.iter().any(|&(from, to)| {
            let first = effects.partition_point(|&point| point.saturating_add(1) < from);
            effects.get(first).is_some_and(|&point| point <= to)
        }) {
            forbidden |= 1 << register;
        }
    }
    forbidden
}

fn push_intervals<R: Clone>(
    intervals: &mut Vec<Interval<R>>,
    value: Value,
    ty: Type,
    ranges: R,
    crosses_call: bool,
    preserved_gprs: u64,
    forbidden_gprs: u16,
) {
    if ty == Type::F80 {
        return; // No register holds one; `x86_64::f80` gives it a home.
    }
    let vector = ty.is_vector();
    let low = Interval {
        value,
        half: 0,
        ranges,
        crosses_call,
        preserved_gprs,
        forbidden_gprs,
        float: ty.is_float() || vector,
        vector,
        spill_units: if vector {
            ty.bytes().unwrap().div_ceil(8)
        } else {
            1
        },
    };
    if ty == Type::I128 {
        let high = Interval {
            half: 1,
            ..low.clone()
        };
        intervals.extend([low, high]);
    } else {
        intervals.push(low);
    }
}

impl Interval {
    /// Whether the value is live at `point`.
    #[cfg(test)]
    fn covers(&self, point: u32) -> bool {
        if let Ranges::One((from, to)) = self.ranges {
            return from <= point && point <= to;
        }
        let i = self.ranges.partition_point(|&(_, to)| to < point);
        self.ranges.get(i).is_some_and(|&(from, _)| from <= point)
    }

    /// Whether the two are ever live at the same point.
    fn intersects(&self, other: &Interval) -> bool {
        // New intervals arrive in start order. An inactive interval may have
        // thousands of ranges behind that start; do not walk those prefixes
        // again for every later candidate.
        let mut i = self.ranges.partition_point(|&(_, to)| to < other.start());
        let mut j = other.ranges.partition_point(|&(_, to)| to < self.start());
        while i < self.ranges.len() && j < other.ranges.len() {
            let (a, b) = (self.ranges[i], other.ranges[j]);
            if a.0 <= b.1 && b.0 <= a.1 {
                return true;
            }
            if a.1 < b.1 {
                i += 1;
            } else {
                j += 1;
            }
        }
        false
    }
}

/// A register-number set covering the entire u8 pool API without allocation.
#[derive(Default)]
struct RegisterMask([u64; 4]);

impl RegisterMask {
    fn insert(&mut self, register: u8) {
        self.0[register as usize / 64] |= 1 << (register % 64);
    }

    fn remove(&mut self, register: u8) {
        self.0[register as usize / 64] &= !(1 << (register % 64));
    }

    fn contains(&self, register: u8) -> bool {
        self.0[register as usize / 64] & (1 << (register % 64)) != 0
    }

    fn sorted_registers(&self) -> Vec<u8> {
        let mut registers = Vec::new();
        for (i, &word) in self.0.iter().enumerate() {
            let mut remaining = word;
            while remaining != 0 {
                registers.push((i * 64 + remaining.trailing_zeros() as usize) as u8);
                remaining &= remaining - 1;
            }
        }
        registers
    }
}

fn register_number(loc: Loc) -> u8 {
    match loc {
        Loc::Reg(r) | Loc::FReg(r) => r,
        Loc::Stack(_) | Loc::Remat(_) => unreachable!("only registers participate in the scan"),
    }
}

/// Intersect proofs only at calls strictly inside actual live ranges. Calls in
/// lifetime holes cannot constrain the value; an unknown call contributes zero.
fn call_preserves(calls: &[(u32, u64)], ranges: &[(u32, u32)]) -> u64 {
    let mut preserved = u64::MAX;
    let mut work = 0;
    for &(from, to) in ranges {
        let start = calls.partition_point(|&(point, _)| point <= from);
        for &(point, mask) in &calls[start..] {
            if point >= to {
                break;
            }
            work += 1;
            // Bound extra proof work on values spanning many call sites.
            if work > 64 {
                return 0;
            }
            preserved &= mask;
            if preserved == 0 {
                return 0;
            }
        }
    }
    preserved
}

/// Crossing a call means being live on both sides of its read point.
fn crosses_call(points: &[u32], from: u32, to: u32) -> bool {
    let next = points.partition_point(|&point| point <= from);
    points.get(next).is_some_and(|&point| point < to)
}

/// The fast tier never materializes lifetime holes, including for spills.
type FastInterval = Interval<[(u32, u32); 1]>;

fn build_fast_intervals(
    func: &Function,
    cfg: &ControlFlowGraph,
    order: &[Block],
    is_call: &dyn Fn(&InstData) -> bool,
    returns_twice: &dyn Fn(&InstData) -> bool,
    selection: &crate::select::Selection,
) -> Vec<FastInterval> {
    profiling::scope!("contiguous-live-intervals");
    backend_scope!(Intervals);
    with_scratch(|scratch| {
        let slots = compute_liveness(func, order, is_call, returns_twice, selection, scratch);
        let Scratch {
            lifetimes,
            calls,
            preserved_calls,
            twice,
            gpr_effect_points,
            ..
        } = scratch;
        let mut intervals = Vec::new();
        for index in 0..func.num_values() {
            let mut range: Option<(u32, u32)> = None;
            let mut across_call = false;
            let mut across_twice = false;
            let mut preserved = if selection.preserved_call_gprs.is_empty() {
                0
            } else {
                u64::MAX
            };
            lifetimes.for_each_range::<false>(index, cfg, order, |from, to| {
                let (start, end) = *range.get_or_insert((from, to));
                range = Some((start.min(from), end.max(to)));
                // Classify before collapsing the envelope. Calls in holes
                // cannot restrict registers or pin a returns-twice lifetime.
                across_call = across_call || crosses_call(calls, from, to);
                across_twice = across_twice || crosses_call(twice, from, to);
                if preserved != 0 {
                    preserved &= call_preserves(preserved_calls, &[(from, to)]);
                }
            });
            if let Some(range) = range {
                let (range, mask) = if across_twice {
                    ((0, slots * 2), 0)
                } else {
                    (range, preserved)
                };
                let value = Value::new(index);
                let ty = func.value_type(value);
                let forbidden = forbidden_gprs(
                    ty,
                    selection.possible_gpr_effects(),
                    gpr_effect_points,
                    &[range],
                );
                push_intervals(
                    &mut intervals,
                    value,
                    ty,
                    [range],
                    across_call,
                    mask,
                    forbidden,
                );
            }
        }
        intervals
    })
}

fn fast_scan<'a>(
    intervals: &'a [FastInterval],
    pools: &Pools,
    locs: &mut [Vec<Option<Loc>>; 2],
) -> Vec<&'a FastInterval> {
    fast_scan_with_priority(intervals, pools, locs, |a, b| b.end().cmp(&a.end()))
}

fn fast_scan_with_priority<'a>(
    intervals: &'a [FastInterval],
    pools: &Pools,
    locs: &mut [Vec<Option<Loc>>; 2],
    priority: impl Fn(&FastInterval, &FastInterval) -> std::cmp::Ordering,
) -> Vec<&'a FastInterval> {
    profiling::scope!("contiguous-linear-scan");
    backend_scope!(Scan);
    let mut sorted: Vec<_> = intervals.iter().collect();
    sorted.sort_unstable_by_key(|iv| (iv.start(), iv.value, iv.half));
    // With no holes, at most one live interval owns each register.
    let mut active: Vec<(&FastInterval, Loc)> = Vec::new();
    let mut spilled = Vec::new();
    for cur in sorted {
        active.retain(|&(iv, _)| iv.end() >= cur.start());
        let (caller, callee, class): (_, _, fn(u8) -> Loc) = if cur.float {
            (
                pools.float_caller_saved,
                pools.float_callee_saved,
                Loc::FReg,
            )
        } else {
            (pools.caller_saved, pools.callee_saved, Loc::Reg)
        };
        let gpr_allowed =
            |r: u8| cur.float || cur.forbidden_gprs & 1u16.checked_shl(r.into()).unwrap_or(0) == 0;
        let caller_allowed = |r: u8| {
            gpr_allowed(r)
                && (!cur.crosses_call
                    || !cur.float
                        && (cur.preserved_gprs & 1u64.checked_shl(r.into()).unwrap_or(0) != 0))
        };
        let callee = if cur.crosses_call && cur.vector {
            &[][..]
        } else {
            callee
        };
        let mut occupied = RegisterMask::default();
        for &(iv, reg) in &active {
            if iv.float == cur.float {
                occupied.insert(register_number(reg));
            }
        }
        let free = caller
            .iter()
            .copied()
            .filter(|&r| caller_allowed(r))
            .chain(callee.iter().copied().filter(|&r| gpr_allowed(r)))
            .find(|&r| !occupied.contains(r));
        if let Some(r) = free {
            let reg = class(r);
            locs[cur.half][cur.value.index()] = Some(reg);
            active.push((cur, reg));
            continue;
        }
        let victim = active
            .iter()
            .enumerate()
            .filter(|(_, (iv, reg))| {
                let r = register_number(*reg);
                iv.float == cur.float
                    && (caller.contains(&r) && caller_allowed(r)
                        || callee.contains(&r) && gpr_allowed(r))
            })
            .max_by(|(_, (a, _)), (_, (b, _))| priority(b, a))
            .map(|(i, _)| i);
        match victim {
            Some(i) if priority(cur, active[i].0).is_gt() => {
                let (evicted, reg) = active.swap_remove(i);
                locs[evicted.half][evicted.value.index()] = None;
                spilled.push(evicted);
                locs[cur.half][cur.value.index()] = Some(reg);
                active.push((cur, reg));
            }
            _ => spilled.push(cur),
        }
    }
    spilled
}

/// The end of a list of segments.
const NO_SEGMENT: u32 = u32::MAX;

/// The points a value occupies within one block, before extending them to the
/// block's header or end where the value is live in or out. Reads have even
/// points, so a segment that starts with one reads a value live into the block.
struct Segment {
    /// The block's position in the allocation order.
    block: u32,
    from: u32,
    to: u32,
    /// The value's segment in a later block.
    next: u32,
}

/// Where each value is live. Sets of live values for every block would grow
/// with the product of blocks and values, so [`Self::for_each_range`] finds one
/// value's blocks at a time.
#[derive(Default)]
struct Lifetimes {
    /// Per reachable block, in order: its header and end points.
    bounds: Vec<(u32, u32)>,
    /// Each block's position in the order, `u32::MAX` if it is unreachable.
    position: Vec<u32>,
    segments: Vec<Segment>,
    /// Each value's first and last segment.
    chains: Vec<(u32, u32)>,
    /// The position of the block holding each value's (non-covered) definition.
    def_block: Vec<u32>,
    /// The last value found live into, and out of, the block at each position.
    marks: Vec<(u32, u32)>,
    stack: Vec<u32>,
    /// The positions of the blocks the last value is live into or out of.
    live: Vec<u32>,
}

impl Lifetimes {
    /// Visits the points `value` occupies in each block, optionally in block order.
    ///
    /// A value is live into exactly the blocks from which a use is reachable
    /// without passing its definition, so this walks backwards from its
    /// upward-exposed uses. Block arguments are ordinary operands of the
    /// predecessor's terminator, and parameters are definitions, so block
    /// arguments need no special case (phi nodes would).
    fn for_each_range<const ORDERED: bool>(
        &mut self,
        value: usize,
        cfg: &ControlFlowGraph,
        order: &[Block],
        mut visit: impl FnMut(u32, u32),
    ) {
        let Self {
            bounds,
            position,
            segments,
            chains,
            def_block,
            marks,
            stack,
            live,
        } = self;
        let mark = value as u32;
        live.clear();
        let first = chains[value].0;
        if first == NO_SEGMENT {
            return;
        }
        let mut next = first;
        while let Some(segment) = segments.get(next as usize) {
            // Most values never leave their block.
            if segment.next == NO_SEGMENT && live.is_empty() && segment.from % 2 == 1 {
                visit(segment.from, segment.to);
                return;
            }
            if segment.from % 2 == 0 {
                marks[segment.block as usize].0 = mark;
                live.push(segment.block);
                stack.push(segment.block);
            }
            next = segment.next;
        }
        while let Some(block) = stack.pop() {
            for pred in cfg.preds(order[block as usize]) {
                let pred = position[pred.index()];
                let Some((live_in, live_out)) = marks.get_mut(pred as usize) else {
                    continue;
                };
                if *live_out != mark {
                    *live_out = mark;
                    if *live_in != mark {
                        live.push(pred);
                    }
                }
                if def_block[value] != pred && *live_in != mark {
                    *live_in = mark;
                    stack.push(pred);
                }
            }
        }
        let extend = |block: usize, (mut from, mut to): (u32, u32), (live_in, live_out)| {
            let (header, end) = bounds[block];
            if live_in == mark {
                from = header;
                to = to.max(header);
            }
            if live_out == mark {
                from = from.min(end);
                to = end;
            }
            (from, to)
        };
        if !ORDERED {
            // Fast takes the envelope and tests call crossings block by block.
            // Emit the blocks with local uses first, clearing their live marks
            // so that the remaining walk only sees blocks without local uses.
            let mut next = first;
            while let Some(segment) = segments.get(next as usize) {
                let block = segment.block as usize;
                let (from, to) = extend(block, (segment.from, segment.to), marks[block]);
                marks[block] = (u32::MAX, u32::MAX);
                visit(from, to);
                next = segment.next;
            }
            for &block in live.iter() {
                let block = block as usize;
                let (live_in, live_out) = marks[block];
                if live_in == mark || live_out == mark {
                    let (from, to) = extend(block, (u32::MAX, 0), (live_in, live_out));
                    visit(from, to);
                }
            }
            return;
        }
        if live.len() >= marks.len() / 8 {
            // The marks already have them in order.
            live.clear();
            let marked = |&block: &u32| {
                let (live_in, live_out) = marks[block as usize];
                live_in == mark || live_out == mark
            };
            live.extend((0..marks.len() as u32).filter(marked));
        } else {
            live.sort_unstable();
        }
        let mut live = live.iter().copied().peekable();
        let mut next = chains[value].0;
        loop {
            let segment = segments.get(next as usize);
            let block = match (segment, live.peek()) {
                (Some(segment), Some(&block)) => block.min(segment.block),
                (Some(segment), None) => segment.block,
                (None, Some(&block)) => block,
                (None, None) => return,
            };
            let (mut from, mut to) = (u32::MAX, 0);
            if let Some(segment) = segment.filter(|segment| segment.block == block) {
                (from, to) = (segment.from, segment.to);
                next = segment.next;
            }
            if live.next_if_eq(&block).is_some() {
                let block = block as usize;
                (from, to) = extend(block, (from, to), marks[block]);
            }
            visit(from, to);
        }
    }
}

/// Arrays for allocating one function, kept per thread so that each
/// function reuses the buffers of the last rather than allocating, zeroing
/// and growing its own.
#[derive(Default)]
struct Scratch {
    lifetimes: Lifetimes,
    open: Vec<Option<(u32, u32)>>,
    touched: Vec<Value>,
    calls: Vec<u32>,
    /// Indexed by program point: the first call read point after it.
    next_call: Vec<u32>,
    /// Effect points by register. All current effects are both early and
    /// apply to definitions, so a range intersects an inclusive pair.
    gpr_effect_points: [Vec<u32>; 16],
    preserved_calls: Vec<(u32, u64)>,
    twice: Vec<u32>,
    list: Vec<(u32, u32)>,
}

thread_local! {
    // Move only the pointer on entry and exit. The slot stays available for
    // nested allocation, for example from a custom call classifier.
    static SCRATCH: std::cell::Cell<Option<Box<Scratch>>> = const { std::cell::Cell::new(None) };
}

impl Scratch {
    /// Arrays this size serve all but the largest functions. Keeping the
    /// arrays of those would hold their memory through the rest of the
    /// compilation for little gain.
    const KEPT_BYTES: usize = 1 << 18;

    fn heap_bytes(&self) -> usize {
        fn bytes<T>(list: &Vec<T>) -> usize {
            list.capacity() * std::mem::size_of::<T>()
        }
        bytes(&self.lifetimes.bounds)
            + bytes(&self.lifetimes.position)
            + bytes(&self.lifetimes.segments)
            + bytes(&self.lifetimes.chains)
            + bytes(&self.lifetimes.def_block)
            + bytes(&self.lifetimes.marks)
            + bytes(&self.lifetimes.stack)
            + bytes(&self.lifetimes.live)
            + bytes(&self.open)
            + bytes(&self.touched)
            + bytes(&self.calls)
            + bytes(&self.next_call)
            + self.gpr_effect_points.iter().map(bytes).sum::<usize>()
            + bytes(&self.preserved_calls)
            + bytes(&self.twice)
            + bytes(&self.list)
    }
}

/// Runs `f` with this thread's scratch arrays.
fn with_scratch<R>(f: impl FnOnce(&mut Scratch) -> R) -> R {
    let mut scratch = SCRATCH
        .try_with(std::cell::Cell::take)
        .ok()
        .flatten()
        .unwrap_or_default();
    let result = f(&mut scratch);
    if scratch.heap_bytes() <= Scratch::KEPT_BYTES {
        let _ = SCRATCH.try_with(|cell| cell.set(Some(scratch)));
    }
    result
}

/// `len` copies of `value` in `list`, reusing its storage.
fn refill<T: Clone>(list: &mut Vec<T>, len: usize, value: T) {
    list.clear();
    list.resize(len, value);
}

/// Live-in and live-out sets, indexed by block.
#[cfg(test)]
struct Liveness {
    live_in: Vec<Vec<Value>>,
    live_out: Vec<Vec<Value>>,
}

#[cfg(test)]
fn liveness(
    func: &Function,
    cfg: &ControlFlowGraph,
    order: &[Block],
    selection: &crate::select::Selection,
) -> Liveness {
    let mut scratch = Scratch::default();
    compute_liveness(func, order, &|_| false, &|_| false, selection, &mut scratch);
    let lifetimes = &mut scratch.lifetimes;
    let mut sets = Liveness {
        live_in: vec![Vec::new(); func.num_blocks()],
        live_out: vec![Vec::new(); func.num_blocks()],
    };
    for value in 0..func.num_values() {
        lifetimes.for_each_range::<true>(value, cfg, order, |_, _| ());
        for &position in &lifetimes.live {
            let block = order[position as usize].index();
            let (live_in, live_out) = lifetimes.marks[position as usize];
            if live_in == value as u32 {
                sets.live_in[block].push(Value::new(value));
            }
            if live_out == value as u32 {
                sets.live_out[block].push(Value::new(value));
            }
        }
    }
    sets
}

/// Extends `v`'s range in the current block to `point`.
fn extend(open: &mut [Option<(u32, u32)>], v: Value, point: u32, touched: &mut Vec<Value>) {
    let range = &mut open[v.index()];
    *range = Some(match *range {
        None => {
            touched.push(v);
            (point, point)
        }
        Some((start, end)) => (start.min(point), end.max(point)),
    });
}

/// Extends the arguments on an invoke's edges to its write point. Both edges
/// copy them after the call: the normal edge once the results are in place,
/// the unwind edge on the way into the landing pad. An argument therefore
/// crosses the call, and a result that the normal edge passes starts at the
/// write point like any other result.
fn extend_invoke_edge_args(
    func: &Function,
    inst: keel_ir::Inst,
    dests: &[keel_ir::BlockCall; 2],
    open: &mut [Option<(u32, u32)>],
    touched: &mut Vec<Value>,
    read: u32,
    write: u32,
) {
    let results = func.inst_results(inst);
    for arg in dests.iter().flat_map(|dest| &dest.args) {
        let arg = func.resolve(*arg);
        if results.contains(&arg) {
            // The operand walk opened it at the read point. Nothing reads
            // it before the call returns.
            debug_assert!(matches!(open[arg.index()], Some((from, _)) if from >= read));
            open[arg.index()] = Some((write, write));
        } else {
            extend(open, arg, write, touched);
        }
    }
}

/// Numbers the program points (see the module docs) and records each block's
/// bounds and segments in `scratch.lifetimes`, and the calls. Returns the
/// number of slots.
fn compute_liveness(
    func: &Function,
    order: &[Block],
    is_call: &dyn Fn(&InstData) -> bool,
    returns_twice: &dyn Fn(&InstData) -> bool,
    selection: &crate::select::Selection,
    scratch: &mut Scratch,
) -> u32 {
    profiling::scope!("liveness");
    backend_scope!(Liveness);
    let n = func.num_blocks();
    let num_values = func.num_values();
    let Scratch {
        lifetimes:
            Lifetimes {
                bounds,
                position,
                segments,
                chains,
                def_block,
                marks,
                ..
            },
        open,
        touched,
        gpr_effect_points,
        calls,
        preserved_calls,
        twice,
        ..
    } = scratch;
    let is_alias = |v: Value| matches!(func.value_def(v), ValueDef::Alias(_));
    bounds.clear();
    segments.clear();
    refill(chains, num_values, (NO_SEGMENT, NO_SEGMENT));
    refill(def_block, num_values, u32::MAX);
    refill(position, n, u32::MAX);
    refill(marks, order.len(), (u32::MAX, u32::MAX));
    // Closing each block drains `touched` and takes every opened range.
    // Only space for additional values needs initialization.
    open.resize(num_values, None);
    touched.clear();
    // Read points of calls, and of calls that return twice, in increasing
    // order.
    calls.clear();
    let default_gpr_effect = selection.default_gpr_effect;
    let gpr_effects = selection.possible_gpr_effects();
    if gpr_effects != 0 {
        for points in gpr_effect_points.iter_mut() {
            points.clear();
        }
    }
    let record_effect = |mut mask: u16, point, events: &mut [Vec<u32>; 16]| {
        while mask != 0 {
            let register = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            events[register].push(point);
        }
    };
    preserved_calls.clear();
    twice.clear();
    // Every parameter gets a range at its header here. Afterwards, those of
    // the entry block that no instruction reads lose theirs.
    let drop_unread = order.first().is_some_and(|&entry| {
        debug_assert_eq!(Some(entry), func.entry_block());
        func.debug_loc.is_none()
            && func.debug_vars.is_empty()
            && !func.block_params(entry).is_empty()
    });
    // Slot `k` owns the read point 2k and the write point 2k + 1.
    let mut slot = 0u32;
    for (b, &block) in (0..).zip(order) {
        position[block.index()] = b;
        let header = 2 * slot + 1;
        slot += 1;
        if default_gpr_effect != 0 && !selection.has_declared_gpr_effects() {
            record_effect(default_gpr_effect, header, gpr_effect_points);
        }
        if selection.landing_pad_gprs != 0
            && let Some(&first) = func.block_insts(block).first()
            && matches!(func.inst_data(first), InstData::LandingPad { .. })
        {
            record_effect(selection.landing_pad_gprs, header, gpr_effect_points);
        }
        for &param in func.block_params(block) {
            def_block[param.index()] = b;
            if !is_alias(param) {
                extend(open, param, header, touched);
            }
        }
        for &inst in func.block_insts(block) {
            let (read, write) = (2 * slot, 2 * slot + 1);
            slot += 1;
            if selection.covered(inst) {
                continue;
            }
            if gpr_effects != 0 {
                record_effect(selection.gpr_effect(inst), read, gpr_effect_points);
            }
            selection.for_each_operand(func, inst, |v| extend(open, v, read, touched));
            let data = func.inst_data(inst);
            if let InstData::Invoke { dests, .. } = data
                && dests.iter().any(|dest| !dest.args.is_empty())
            {
                extend_invoke_edge_args(func, inst, dests, open, touched, read, write);
            }
            for &result in func.inst_results(inst) {
                def_block[result.index()] = b;
                // An alias's instruction is dead; its result goes nowhere,
                // and neither does an omitted one.
                if !is_alias(result) && !selection.omitted_defs.contains(&result) {
                    extend(open, result, write, touched);
                }
            }
            if is_call(data) {
                calls.push(read);
                if !selection.preserved_call_gprs.is_empty() {
                    preserved_calls.push((
                        read,
                        selection
                            .preserved_call_gprs
                            .get(&inst)
                            .copied()
                            .unwrap_or(0),
                    ));
                }
            }
            if returns_twice(data) {
                twice.push(read);
            }
        }
        // The terminator's write point: values live out survive the
        // block-argument copies on the way out.
        bounds.push((header, 2 * slot - 1));
        for v in touched.drain(..) {
            let (from, to) = open[v.index()].take().unwrap();
            let index = segments.len() as u32;
            segments.push(Segment {
                block: b,
                from,
                to,
                next: NO_SEGMENT,
            });
            let (first, last) = &mut chains[v.index()];
            match segments.get_mut(*last as usize) {
                Some(segment) => segment.next = index,
                None => *first = index,
            }
            *last = index;
        }
    }
    if drop_unread {
        let header = bounds[0].0;
        for param in func.block_params(order[0]) {
            let chain = &mut chains[param.index()];
            if segments.get(chain.0 as usize).is_some_and(|segment| {
                segment.from == header && segment.to == header && segment.next == NO_SEGMENT
            }) {
                *chain = (NO_SEGMENT, NO_SEGMENT);
            }
        }
    }
    slot
}

/// Builds one interval per defined value: the program points of each
/// reachable block it occupies, live in or live out of.
fn build_intervals(
    func: &Function,
    cfg: &ControlFlowGraph,
    order: &[Block],
    is_call: &dyn Fn(&InstData) -> bool,
    returns_twice: &dyn Fn(&InstData) -> bool,
    selection: &crate::select::Selection,
) -> Vec<Interval> {
    profiling::scope!("live-intervals");
    backend_scope!(Intervals);
    with_scratch(|scratch| {
        let slot = compute_liveness(func, order, is_call, returns_twice, selection, scratch);
        intervals_from_liveness(func, cfg, order, selection, slot, scratch)
    })
}

fn intervals_from_liveness(
    func: &Function,
    cfg: &ControlFlowGraph,
    order: &[Block],
    selection: &crate::select::Selection,
    slot: u32,
    scratch: &mut Scratch,
) -> Vec<Interval> {
    let Scratch {
        lifetimes,
        calls,
        next_call,
        gpr_effect_points,
        preserved_calls,
        twice,
        list,
        ..
    } = scratch;

    // The first call after each point, so that each range tests for a call
    // with one lookup rather than a search of every call in the function.
    next_call.clear();
    if !calls.is_empty() {
        for &call in calls.iter() {
            next_call.resize(call as usize, call);
        }
        next_call.resize(2 * slot as usize + 1, u32::MAX);
    }
    let crosses_ordinary_call = |iv: &[(u32, u32)]| {
        !next_call.is_empty() && iv.iter().any(|&(from, to)| next_call[from as usize] < to)
    };
    let mut intervals = Vec::new();
    for i in 0..func.num_values() {
        list.clear();
        lifetimes.for_each_range::<true>(i, cfg, order, |from, to| match list.last_mut() {
            // A value live out of the previous block and into this one
            // continues its range. No instruction owns the intervening point.
            Some((_, last_to)) if *last_to + 2 >= from => *last_to = to,
            _ => list.push((from, to)),
        });
        if list.is_empty() {
            continue;
        }
        let across_call = crosses_ordinary_call(list);
        let crosses_twice =
            !twice.is_empty() && list.iter().any(|&(from, to)| crosses_call(twice, from, to));
        let preserved_gprs = if selection.preserved_call_gprs.is_empty() || crosses_twice {
            0
        } else {
            call_preserves(preserved_calls, list)
        };
        let ranges = if crosses_twice {
            Ranges::One((0, slot * 2))
        } else {
            Ranges::from(&list[..])
        };
        let value = Value::new(i);
        let ty = func.value_type(value);
        let forbidden = forbidden_gprs(
            ty,
            selection.possible_gpr_effects(),
            gpr_effect_points,
            ranges.as_ref(),
        );
        push_intervals(
            &mut intervals,
            value,
            ty,
            ranges,
            across_call,
            preserved_gprs,
            forbidden,
        );
    }
    intervals
}

/// Gives each interval a register from `pools` or spills it, evicting the
/// latest endpoint. Fills in the register locations and returns the spilled
/// intervals.
#[cfg(feature = "experimental-regalloc")]
fn linear_scan<'a>(
    intervals: &'a [Interval],
    pools: &Pools,
    locs: &mut [Vec<Option<Loc>>; 2],
    hints: &crate::select::Hints,
) -> Vec<&'a Interval> {
    linear_scan_with_priority(intervals, pools, locs, hints, |a, b| b.end().cmp(&a.end()))
}

/// A higher priority keeps a value in a register. Full compares spill costs
/// (see `weighted`); the other scans prefer the earliest endpoint.
#[cfg(feature = "experimental-regalloc")]
fn linear_scan_with_priority<'a>(
    intervals: &'a [Interval],
    pools: &Pools,
    locs: &mut [Vec<Option<Loc>>; 2],
    hints: &crate::select::Hints,
    priority: impl Fn(&Interval, &Interval) -> std::cmp::Ordering,
) -> Vec<&'a Interval> {
    linear_scan_with_preferences(intervals, pools, locs, hints, priority, false)
}

fn linear_scan_with_preferences<'a>(
    intervals: &'a [Interval],
    pools: &Pools,
    locs: &mut [Vec<Option<Loc>>; 2],
    hints: &crate::select::Hints,
    priority: impl Fn(&Interval, &Interval) -> std::cmp::Ordering,
    callee_first: bool,
) -> Vec<&'a Interval> {
    profiling::scope!("linear-scan");
    backend_scope!(Scan);
    // Visit by (start, value, half). Built intervals already come in
    // (value, half) order, so a counting sort on the start point, stable in
    // index order, gives that directly; otherwise sort packed integer keys
    // rather than re-reading each interval's ranges for every comparison.
    let in_value_order = intervals
        .windows(2)
        .all(|w| (w[0].value, w[0].half) < (w[1].value, w[1].half));
    let order: Vec<u32> = if in_value_order {
        let last = intervals.iter().map(Interval::start).max().unwrap_or(0) as usize;
        let mut start = vec![0u32; last + 2];
        for iv in intervals {
            start[iv.start() as usize + 1] += 1;
        }
        for p in 0..=last {
            start[p + 1] += start[p];
        }
        let mut order = vec![0; intervals.len()];
        for (i, iv) in intervals.iter().enumerate() {
            let slot = &mut start[iv.start() as usize];
            order[*slot as usize] = i as u32;
            *slot += 1;
        }
        order
    } else {
        let mut keys: Vec<(u64, u64)> = (intervals.iter().enumerate())
            .map(|(i, iv)| {
                let primary = u64::from(iv.start()) << 32 | iv.value.index() as u64;
                (primary, (iv.half as u64) << 32 | i as u64)
            })
            .collect();
        keys.sort_unstable();
        keys.into_iter().map(|(_, i)| i as u32).collect()
    };
    let sorted = order.into_iter().map(|i| &intervals[i as usize]);

    // Pool membership as masks, so a candidate test is a bit test rather
    // than a search of the pool. Indexed by class (1 for SIMD/FP).
    let mask_of = |pool: &[u8]| {
        let mut mask = RegisterMask::default();
        for &r in pool {
            mask.insert(r);
        }
        mask
    };
    let caller_masks = [
        mask_of(pools.caller_saved),
        mask_of(pools.float_caller_saved),
    ];
    let callee_masks = [
        mask_of(pools.callee_saved),
        mask_of(pools.float_callee_saved),
    ];

    // Intervals holding a register, with that register: live at the
    // current point (active), or in a hole (inactive).
    let mut active: Vec<Held> = Vec::new();
    let mut inactive: Vec<Held> = Vec::new();
    let mut spilled = Vec::new();
    // No active interval leaves its current range before the point after
    // this one, and no inactive interval reaches its next range before this
    // one: until then the lists need no maintenance.
    let mut active_until = u32::MAX;
    let mut inactive_until = u32::MAX;
    // Intervals may share a register through lifetime holes, but only one
    // can hold it at the current point. Track those active registers by class.
    let mut occupied = [RegisterMask::default(), RegisterMask::default()];
    for cur in sorted {
        let pos = cur.start();
        // Intervals that have ended give up their register; the others
        // move between active and inactive as they enter or leave holes.
        if pos > active_until {
            let mut until = u32::MAX;
            active.retain_mut(|held| {
                if held.until >= pos || held.end >= pos && held.refresh(pos) {
                    until = until.min(held.until);
                    return true;
                }
                occupied[held.float as usize].remove(held.number);
                // Into a hole, after the intervals already in one: next live
                // after `pos`, so unchanged by the update of those below.
                if held.end >= pos {
                    inactive_until = inactive_until.min(held.until);
                    inactive.push(*held);
                }
                false
            });
            active_until = until;
        }
        if pos >= inactive_until {
            let mut until = u32::MAX;
            inactive.retain_mut(|held| {
                if held.until > pos {
                    until = until.min(held.until);
                    true
                } else if held.end < pos {
                    false
                } else if held.refresh(pos) {
                    occupied[held.float as usize].insert(held.number);
                    active_until = active_until.min(held.until);
                    active.push(*held);
                    false
                } else {
                    until = until.min(held.until);
                    true
                }
            });
            inactive_until = until;
        }

        // Live across a call: only a callee-saved register survives it.
        // Otherwise prefer caller-saved ones, which need no save/restore.
        let (caller_saved, callee_saved, class): (_, _, fn(u8) -> Loc) = if cur.float {
            (
                pools.float_caller_saved,
                pools.float_callee_saved,
                Loc::FReg,
            )
        } else {
            (pools.caller_saved, pools.callee_saved, Loc::Reg)
        };
        let callers = caller_saved;
        let vector_across_call = cur.crosses_call && cur.vector;
        let callee_saved = if vector_across_call {
            &[][..]
        } else {
            callee_saved
        };
        let caller_mask = &caller_masks[cur.float as usize];
        let callee_mask = &callee_masks[cur.float as usize];
        // Compute this once, rather than rescanning inactive for every
        // candidate register and again for every eviction candidate.
        let held_by_class = &occupied[cur.float as usize];
        // An inactive interval is next live at its `until`, after this
        // point: `cur` can only meet it if it lives that long.
        let mut blocked = RegisterMask::default();
        let end = cur.end();
        for held in &inactive {
            if held.float == cur.float
                && held.until <= end
                && !blocked.contains(held.number)
                && held.iv.intersects(cur)
            {
                blocked.insert(held.number);
            }
        }
        // Registers this interval can hold, excluding holes occupied by
        // an inactive interval that overlaps it.
        let mut unblocked = RegisterMask::default();
        for (w, word) in unblocked.0.iter_mut().enumerate() {
            let callers = match (cur.crosses_call, cur.float, w) {
                (false, ..) => caller_mask.0[w],
                (true, false, 0) => caller_mask.0[0] & cur.preserved_gprs,
                (true, ..) => 0,
            };
            let callees = if vector_across_call {
                0
            } else {
                callee_mask.0[w]
            };
            *word = (callers | callees) & !blocked.0[w];
            if w == 0 {
                *word &= !u64::from(cur.forbidden_gprs);
            }
        }
        let available_number = |n: u8| unblocked.contains(n) && !held_by_class.contains(n);
        let available = |r: Loc| match r {
            Loc::Reg(n) if !cur.float => available_number(n),
            Loc::FReg(n) if cur.float => available_number(n),
            _ => false,
        };
        let physical = (!cur.float && !cur.vector && cur.half == 0)
            .then(|| hints.gpr(cur.value, available_number))
            .flatten()
            .map(Loc::Reg);
        let preferred = physical.or_else(|| {
            if hints.is_empty() {
                None
            } else {
                hints
                    .get(cur.value)
                    .and_then(|v| locs[cur.half][v.index()])
                    .filter(|&r| available(r))
            }
        });
        let callee = (callee_first && cur.crosses_call && !cur.float)
            .then(|| {
                preferred
                    .filter(|r| callee_saved.iter().any(|&n| class(n) == *r))
                    .or_else(|| {
                        callee_saved
                            .iter()
                            .copied()
                            .find(|&n| available_number(n))
                            .map(class)
                    })
            })
            .flatten();
        let free = callee.or(preferred).or_else(|| {
            callers
                .iter()
                .chain(callee_saved)
                .copied()
                .find(|&n| available_number(n))
                .map(class)
        });
        if let Some(reg) = free {
            locs[cur.half][cur.value.index()] = Some(reg);
            occupied[cur.float as usize].insert(register_number(reg));
            let held = Held::new(cur, reg);
            active_until = active_until.min(held.until);
            active.push(held);
            continue;
        }

        // Out of registers. Choose the lowest-priority eligible active
        // interval. Replace it only if keeping `cur` is more valuable.
        let victim = active
            .iter()
            .enumerate()
            .filter(|(_, held)| held.float == cur.float && unblocked.contains(held.number))
            .max_by(|(_, a), (_, b)| priority(b.iv, a.iv))
            .map(|(i, _)| i);
        match victim {
            Some(i) if priority(cur, active[i].iv).is_gt() => {
                let Held {
                    iv: evicted, reg, ..
                } = active.swap_remove(i);
                locs[evicted.half][evicted.value.index()] = None;
                spilled.push(evicted);
                locs[cur.half][cur.value.index()] = Some(reg);
                // The register remains occupied by the same class.
                let held = Held::new(cur, reg);
                active_until = active_until.min(held.until);
                active.push(held);
            }
            _ => spilled.push(cur),
        }
    }
    spilled
}

/// An interval holding a register during the scan, with its end cached.
#[derive(Clone, Copy)]
struct Held<'a> {
    iv: &'a Interval,
    reg: Loc,
    end: u32,
    /// While active, the end of the range covering the current point; while
    /// inactive, the start of the next range.
    until: u32,
    number: u8,
    float: bool,
}

impl<'a> Held<'a> {
    /// `iv` held from its start, which its first range covers.
    fn new(iv: &'a Interval, reg: Loc) -> Self {
        Self {
            iv,
            reg,
            end: iv.end(),
            until: iv.ranges[0].1,
            number: register_number(reg),
            float: iv.float,
        }
    }

    /// Whether the interval covers `pos`, at most its end, updating `until`.
    fn refresh(&mut self, pos: u32) -> bool {
        let ranges = &self.iv.ranges;
        let i = ranges.partition_point(|&(_, to)| to < pos);
        let (from, to) = ranges[i];
        if from <= pos {
            self.until = to;
            true
        } else {
            self.until = from;
            false
        }
    }
}

/// Gives each spilled interval a stack slot, reusing the slots of intervals
/// that have ended: linear scan again, with as many "registers" as needed.
/// Returns the number of slots.
fn assign_spill_slots<R: AsRef<[(u32, u32)]>>(
    spilled: &mut [&Interval<R>],
    locs: &mut [Vec<Option<Loc>>; 2],
) -> u32 {
    profiling::scope!("spill-slot-assignment");
    backend_scope!(SpillSlots);
    spilled.sort_unstable_by_key(|iv| (iv.start(), iv.value, iv.half));
    let mut count = 0;
    // Separate pools keep each reused home's width stable. Vector homes take
    // two eight-byte units; the bitset still tracks one home per live vector.
    for units in [1, 2, 4, 8] {
        let base = count;
        let mut slots = SpillSlots::default();
        for iv in spilled.iter().filter(|iv| iv.spill_units == units) {
            let slot = base + units * slots.assign(iv.start(), iv.end());
            locs[iv.half][iv.value.index()] = Some(Loc::Stack(slot));
        }
        count += units * slots.count;
    }
    count
}

struct SpillHome<'a> {
    end: u32,
    owners: Vec<&'a Interval>,
}

/// Prefer copy partners' noninterfering homes, including bounded searches
/// through lifetime holes. The bitmap supplies span-based reuse after the
/// search budget. Returns the number of eight-byte spill units.
fn assign_compact_spill_slots(
    func: &Function,
    spilled: &mut [&Interval],
    locs: &mut [Vec<Option<Loc>>; 2],
    hints: &crate::select::Hints,
) -> u32 {
    if spilled.is_empty() {
        return 0;
    }
    // Store all symmetric copy edges once, in value-indexed contiguous slices.
    let mut pairs = Vec::new();
    let mut starts = vec![0u32; func.num_values() + 1];
    for (_, inst) in func.layout_insts() {
        for edge in func.inst_data(inst).branch_dests() {
            for (&param, &arg) in func.block_params(edge.block).iter().zip(&edge.args) {
                let arg = func.resolve(arg);
                if param != arg {
                    pairs.push((param, arg));
                    starts[param.index() + 1] += 1;
                    starts[arg.index() + 1] += 1;
                }
            }
        }
    }
    for i in 1..starts.len() {
        starts[i] += starts[i - 1];
    }
    let mut next = starts.clone();
    let mut edges = vec![Value::new(0); 2 * pairs.len()];
    for (a, b) in pairs {
        edges[next[a.index()] as usize] = b;
        edges[next[b.index()] as usize] = a;
        next[a.index()] += 1;
        next[b.index()] += 1;
    }
    profiling::scope!("spill-slot-assignment");
    backend_scope!(SpillSlots);
    spilled.sort_unstable_by_key(|iv| (iv.start(), iv.value, iv.half));
    let mut count = 0;
    // Separate pools keep each reused home's width stable. The bitmap tracks
    // each home regardless of its number of eight-byte units.
    for units in [1, 2, 4, 8] {
        let base = count;
        let mut homes: Vec<SpillHome<'_>> = Vec::new();
        let mut slots = SpillSlots::default();
        // Bound both precise range checks and visits to homes/owners. The
        // bitmap supplies ordinary span-based reuse once discovery is spent.
        let mut range_budget = 65_536usize;
        let mut search_budget = 1_048_576usize;
        for iv in spilled.iter().copied().filter(|iv| iv.spill_units == units) {
            let home_count = homes.len();
            let mut available = |slot: usize| {
                let Some(home) = homes.get_mut(slot) else {
                    return Some(false);
                };
                let cost = 1 + home.owners.len();
                if cost > search_budget {
                    search_budget = 0;
                    return None;
                }
                search_budget -= cost;
                if home.end < iv.start() {
                    home.owners.clear();
                    return Some(true);
                }
                home.owners.retain(|owner| owner.end() >= iv.start());
                Some(home.owners.iter().all(|owner| {
                    let cost = owner.ranges.len() + iv.ranges.len();
                    if cost > range_budget {
                        return false;
                    }
                    range_budget -= cost;
                    !owner.intersects(iv)
                }))
            };
            let preferred = hints
                .get(iv.value)
                .into_iter()
                .chain(
                    edges[starts[iv.value.index()] as usize..starts[iv.value.index() + 1] as usize]
                        .iter()
                        .copied(),
                )
                .filter_map(|value| {
                    let Loc::Stack(home) = locs[iv.half][value.index()]? else {
                        return None;
                    };
                    let relative = home.checked_sub(base)?;
                    relative
                        .is_multiple_of(units)
                        .then_some((relative / units) as usize)
                })
                .find(|&slot| available(slot) == Some(true))
                .or_else(|| {
                    for slot in 0..home_count {
                        match available(slot) {
                            Some(true) => return Some(slot),
                            Some(false) => {}
                            None => break,
                        }
                    }
                    None
                });
            let slot = slots.assign_preferred(iv.start(), iv.end(), preferred.map(|s| s as u32));
            if slot as usize == homes.len() {
                homes.push(SpillHome {
                    end: iv.end(),
                    owners: Vec::new(),
                });
            }
            let home = &mut homes[slot as usize];
            if home.end < iv.start() {
                home.owners.clear();
            }
            home.end = home.end.max(iv.end());
            home.owners.push(iv);
            locs[iv.half][iv.value.index()] = Some(Loc::Stack(base + units * slot));
        }
        count += units * slots.count;
    }
    count
}

/// Assign the lowest free stack slot after expiring intervals in start order.
/// The occupancy words avoid scanning every active interval for every smaller
/// slot when pressure is high; expiration retains inclusive range endpoints.
#[derive(Default)]
struct SpillSlots {
    // Inclusive endpoints, earliest first, with their slots. An entry is stale
    // once a later owner extends the slot's span in `ends`.
    active: std::collections::BinaryHeap<std::cmp::Reverse<(u32, u32)>>,
    ends: Vec<u32>,
    // Most functions never need more than 64 slots. Keep their occupancy
    // inline and allocate extra words only under greater spill pressure.
    first_occupied: u64,
    occupied_tail: Vec<u64>,
    count: u32,
}

impl SpillSlots {
    fn assign(&mut self, start: u32, end: u32) -> u32 {
        self.assign_preferred(start, end, None)
    }

    // The caller proves that a preferred home has no intersecting owner.
    fn assign_preferred(&mut self, start: u32, end: u32, preferred: Option<u32>) -> u32 {
        while let Some(&std::cmp::Reverse((until, slot))) = self.active.peek()
            && until < start
        {
            self.active.pop();
            if self.ends[slot as usize] == until {
                *self.word(slot) &= !(1 << (slot % 64));
            }
        }
        let preferred = preferred.filter(|&slot| slot < self.count);
        if let Some(slot) = preferred {
            let bit = 1u64 << (slot % 64);
            let word = self.word(slot);
            let occupied = *word & bit != 0;
            *word |= bit;
            // Several disjoint live ranges can share one home. Retain
            // occupancy until the last owner's span ends.
            let until = &mut self.ends[slot as usize];
            if !occupied || *until < end {
                *until = end;
                self.active.push(std::cmp::Reverse((end, slot)));
            }
            return slot;
        }
        let slot = if self.first_occupied != u64::MAX {
            let bit = self.first_occupied.trailing_ones();
            self.first_occupied |= 1u64 << bit;
            bit
        } else {
            let word = match self.occupied_tail.iter().position(|&bits| bits != u64::MAX) {
                Some(word) => word,
                None => {
                    self.occupied_tail.push(0);
                    self.occupied_tail.len() - 1
                }
            };
            let bit = self.occupied_tail[word].trailing_ones();
            self.occupied_tail[word] |= 1u64 << bit;
            (word as u32 + 1) * 64 + bit
        };
        self.active.push(std::cmp::Reverse((end, slot)));
        if slot == self.count {
            self.count += 1;
            self.ends.push(end);
        } else {
            self.ends[slot as usize] = end;
        }
        slot
    }

    fn word(&mut self, slot: u32) -> &mut u64 {
        match slot / 64 {
            0 => &mut self.first_occupied,
            word => &mut self.occupied_tail[word as usize - 1],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use keel_ir::{Module, parse};

    fn function(src: &str) -> Function {
        let module: Module = parse(src).expect("test IR parses");
        module.functions.into_iter().next().expect("one function")
    }

    #[test]
    fn physical_preferences_respect_pool_membership_and_interference() {
        let func = function(
            "func @f(i64, i64) -> i64 {\nblock0(v0:i64,v1:i64):\n v2 = iadd v0,v1\n return v2\n}",
        );
        let pools = Pools {
            caller_saved: &[0, 1],
            callee_saved: &[],
            float_caller_saved: &[],
            float_callee_saved: &[],
        };
        let mut selection = crate::select::Selection::default();
        selection.hints.prefer_gpr(Value::new(0), 1);
        selection.hints.prefer_gpr(Value::new(1), 1);
        selection.hints.prefer_gpr(Value::new(2), 250);
        for tier in [AllocationTier::Full, AllocationTier::Compact] {
            let alloc = allocate_tier(&func, &pools, |_| false, |_| false, &selection, tier);
            assert_eq!(alloc.loc(Value::new(0)), Some(Loc::Reg(1)));
            assert_eq!(alloc.loc(Value::new(1)), Some(Loc::Reg(0)));
            assert!(matches!(alloc.loc(Value::new(2)), Some(Loc::Reg(0 | 1))));
        }
    }

    #[test]
    fn ranked_physical_preferences_use_the_most_frequent_available_register() {
        let mut hints = crate::select::Hints::default();
        let value = Value::new(0);
        hints.rank_abi_gprs();
        hints.prefer_gpr(value, 4);
        hints.prefer_gpr(value, 1);
        assert_eq!(hints.gpr(value, |_| true), Some(4));
        hints.prefer_gpr(value, 1);
        hints.prefer_gpr(value, 2);
        assert_eq!(hints.gpr(value, |_| true), Some(1));
        assert_eq!(hints.gpr(value, |r| r != 1), Some(4));
        assert_eq!(hints.gpr(value, |r| r == 2), Some(2));
        assert_eq!(hints.gpr(value, |_| false), None);
    }

    #[test]
    fn physical_preferences_cannot_put_live_values_in_call_clobbers() {
        let func = function(
            "decl @clobber()\nfunc @f(i64, i64) -> i64 {\nblock0(v0:i64,v1:i64):\n call @clobber()\n v2 = iadd v0,v1\n return v2\n}",
        );
        let pools = Pools {
            caller_saved: &[0, 1],
            callee_saved: &[3],
            float_caller_saved: &[],
            float_callee_saved: &[],
        };
        let mut selection = crate::select::Selection::default();
        selection.hints.prefer_gpr(Value::new(0), 1);
        selection.hints.prefer_gpr(Value::new(1), 3);
        for tier in [AllocationTier::Full, AllocationTier::Compact] {
            let alloc = allocate_tier(
                &func,
                &pools,
                |d| matches!(d, InstData::Call { .. }),
                |_| false,
                &selection,
                tier,
            );
            for value in [Value::new(0), Value::new(1)] {
                assert!(matches!(
                    alloc.loc(value),
                    Some(Loc::Reg(3) | Loc::Stack(_))
                ));
            }
            assert_ne!(alloc.loc(Value::new(0)), alloc.loc(Value::new(1)));
        }
    }

    fn intervals(func: &Function) -> Vec<Interval> {
        let cfg = ControlFlowGraph::compute(func);
        let order = DominatorTree::compute(func, &cfg).rpo().to_vec();
        build_intervals(
            func,
            &cfg,
            &order,
            &|d| matches!(d, InstData::Call { .. }),
            &|_| false,
            &crate::select::Selection::default(),
        )
    }

    fn interval(intervals: &[Interval], index: usize) -> &Interval {
        intervals
            .iter()
            .find(|iv| iv.value.index() == index)
            .expect("value has an interval")
    }

    #[test]
    fn ymm_and_xmm_share_the_simd_bank_with_exact_wide_spill_homes() {
        let func = function(
            "decl @clobber()\nfunc @f(ptr, ptr) {\nblock0(v0: ptr, v1: ptr):\n v2 = load.i32x8 v0\n v3 = load.i32x8 v0\n v4 = load.f64x2 v1\n call @clobber()\n v5 = viadd v2, v3\n store v5, v0\n store v4, v1\n return\n}",
        );
        let pools = Pools {
            caller_saved: &[9],
            callee_saved: &[19],
            float_caller_saved: &[19],
            float_callee_saved: &[8],
        };
        for tier in [
            AllocationTier::Fast,
            AllocationTier::Full,
            AllocationTier::Compact,
        ] {
            let a = allocate_tier(
                &func,
                &pools,
                |d: &InstData| matches!(d, InstData::Call { .. }),
                |_: &InstData| false,
                &crate::select::Selection::default(),
                tier,
            );
            let homes: [u32; 3] = [2, 3, 4].map(|v| match a.loc(Value::new(v)).unwrap() {
                Loc::Stack(s) => s,
                other => panic!("cross-call SIMD value in {other:?}"),
            });
            for (i, units) in [4, 4, 2].into_iter().enumerate() {
                assert!(homes[i] + units <= a.spill_slots);
                for j in 0..i {
                    assert!(homes[i] + units <= homes[j] || homes[j] + 4 <= homes[i]);
                }
            }
            assert!(a.float_callee_saved_used.is_empty());
        }
    }

    #[test]
    fn zmm_ymm_and_xmm_spill_homes_preserve_every_byte() {
        let func = function(
            "decl @clobber()\nfunc @f(ptr) {\nblock0(v0:ptr):\n v1 = load.i64x8 v0\n v2 = load.i32x8 v0\n v3 = load.i32x4 v0\n call @clobber()\n store v1,v0\n store v2,v0\n store v3,v0\n return\n}",
        );
        let pools = Pools {
            caller_saved: &[],
            callee_saved: &[],
            float_caller_saved: &[0],
            float_callee_saved: &[],
        };
        for tier in [
            AllocationTier::Fast,
            AllocationTier::Full,
            AllocationTier::Compact,
        ] {
            let allocation = allocate_tier(
                &func,
                &pools,
                |data| matches!(data, InstData::Call { .. }),
                |_| false,
                &crate::select::Selection::default(),
                tier,
            );
            let homes = [1, 2, 3].map(|v| match allocation.loc(Value::new(v)).unwrap() {
                Loc::Stack(slot) => slot,
                other => panic!("cross-call SIMD value in {other:?}"),
            });
            let widths = [8, 4, 2];
            for i in 0..homes.len() {
                assert!(homes[i] + widths[i] <= allocation.spill_slots);
                for j in 0..i {
                    assert!(
                        homes[i] + widths[i] <= homes[j] || homes[j] + widths[j] <= homes[i],
                        "overlapping SIMD spill homes"
                    );
                }
            }
        }
    }

    #[test]
    fn vector_spills_keep_two_units_and_do_not_use_partial_callee_saves() {
        let func = function(
            "decl @clobber()\nfunc @f(ptr) {\nblock0(v0: ptr):\n              v1 = load.i32x4 v0\n v2 = load.i32x4 v0\n call @clobber()\n              v3 = viadd v1, v2\n store v3, v0\n return\n}",
        );
        let pools = Pools {
            caller_saved: &[9],
            callee_saved: &[19],
            float_caller_saved: &[19],
            float_callee_saved: &[8],
        };
        for tier in [
            AllocationTier::Fast,
            AllocationTier::Full,
            AllocationTier::Compact,
        ] {
            let allocation = allocate_tier(
                &func,
                &pools,
                |data: &InstData| matches!(data, InstData::Call { .. }),
                |_: &InstData| false,
                &crate::select::Selection::default(),
                tier,
            );
            let homes: Vec<_> = [Value::new(1), Value::new(2)]
                .into_iter()
                .map(|v| match allocation.loc(v).unwrap() {
                    Loc::Stack(slot) => slot,
                    loc => panic!("cross-call vector assigned to {loc:?}"),
                })
                .collect();
            assert!(homes[0].abs_diff(homes[1]) >= 2);
            assert!(homes.iter().all(|s| s + 2 <= allocation.spill_slots));
        }
    }

    #[cfg(feature = "experimental-regalloc")]
    #[test]
    fn rematerialization_priority_evicts_cheap_values_before_longer_expensive_values() {
        let pools = Pools {
            caller_saved: &[9],
            callee_saved: &[],
            float_caller_saved: &[],
            float_callee_saved: &[],
        };
        let intervals = [
            Interval {
                value: Value::new(0),
                half: 0,
                ranges: vec![(0, 5)].into(),
                crosses_call: false,
                preserved_gprs: 0,
                forbidden_gprs: 0,
                float: false,
                vector: false,
                spill_units: 1,
            },
            Interval {
                value: Value::new(1),
                half: 0,
                ranges: vec![(2, 9)].into(),
                crosses_call: false,
                preserved_gprs: 0,
                forbidden_gprs: 0,
                float: false,
                vector: false,
                spill_units: 1,
            },
        ];
        let fast = intervals.each_ref().map(|iv| FastInterval {
            value: iv.value,
            half: iv.half,
            ranges: [(iv.start(), iv.end())],
            crosses_call: iv.crosses_call,
            preserved_gprs: iv.preserved_gprs,
            forbidden_gprs: 0,
            float: iv.float,
            vector: iv.vector,
            spill_units: iv.spill_units,
        });
        // With no eligible recipes, the longer interval is spilled as usual.
        // Marking the shorter first value cheap must instead preserve the
        // expensive current value, despite its later endpoint.
        for eligible in [[false, false], [true, false]] {
            let mut locs = [vec![None; 2], vec![None; 2]];
            let spilled = fast_scan_with_priority(&fast, &pools, &mut locs, |a, b| {
                (!eligible[a.value.index()])
                    .cmp(&(!eligible[b.value.index()]))
                    .then_with(|| b.end().cmp(&a.end()))
            });
            let expected = usize::from(!eligible[0]);
            assert_eq!(spilled.len(), 1);
            assert_eq!(spilled[0].value.index(), expected);

            let mut locs = [vec![None; 2], vec![None; 2]];
            let spilled = linear_scan_with_priority(
                &intervals,
                &pools,
                &mut locs,
                &Default::default(),
                |a, b| {
                    (!eligible[a.value.index()])
                        .cmp(&(!eligible[b.value.index()]))
                        .then_with(|| b.end().cmp(&a.end()))
                },
            );
            assert_eq!(spilled.len(), 1);
            assert_eq!(spilled[0].value.index(), expected);
        }
    }

    fn check_spill_slots_against_reference(intervals: impl IntoIterator<Item = (u32, u32)>) {
        let mut slots = SpillSlots::default();
        let mut reference = Vec::new();
        let mut count = 0;
        for (i, (start, end)) in intervals.into_iter().enumerate() {
            reference.retain(|&(until, _)| until >= start);
            let expected = (0..)
                .find(|&slot| reference.iter().all(|&(_, used)| used != slot))
                .unwrap();
            reference.push((end, expected));
            count = count.max(expected + 1);
            assert_eq!(
                slots.assign(start, end),
                expected,
                "interval {i}: {start}..={end}"
            );
            assert_eq!(slots.count, count);
        }
    }

    #[test]
    fn spill_slots_match_lowest_free_reference() {
        // Include inclusive endpoint collisions, large simultaneous pressure,
        // holes in the free slots, and complete expiration between groups.
        for pattern in 0..8u32 {
            let mut start = 0;
            check_spill_slots_against_reference((0..1024u32).map(|i| {
                start += match pattern {
                    0 => 0,
                    1 => 1,
                    2 => i % 3,
                    3 => {
                        if i % 131 == 0 {
                            1024
                        } else {
                            0
                        }
                    }
                    _ => (i.wrapping_mul(1664525).wrapping_add(pattern) >> 20) % 5,
                };
                let end = start
                    + match pattern {
                        0 => i % 17,
                        1 => 127,
                        2 => i % 257,
                        3 => 1 + i % 128,
                        _ => (i.wrapping_mul(1013904223) >> 17) % 513,
                    };
                (start, end)
            }));
        }
    }

    #[test]
    fn spill_slots_expiry_boundaries_match_reference() {
        check_spill_slots_against_reference([
            (0, 100),
            (1, 5),     // A new end precedes the previous minimum.
            (5, 5),     // Equal endpoints still occupy distinct homes.
            (6, 7),     // Expire both short owners, keeping the long owner.
            (8, 8),     // Recompute the minimum after partial expiration.
            (101, 200), // Expire all owners before refilling.
            (102, 102),
            (103, 103),
            (u32::MAX, u32::MAX),
            (u32::MAX, u32::MAX), // MAX is an endpoint, not an empty sentinel.
        ]);
        // The helper's existing behavior also permits starts out of order.
        check_spill_slots_against_reference([(10, 20), (0, 5), (6, 9), (4, 4), (21, 21)]);
        // Exercise retained and expired bits in each of three occupancy words.
        check_spill_slots_against_reference(
            (0..193)
                .map(|i| (0, i % 3))
                .chain((0..193).map(|i| (i / 65 + 1, i / 65 + 2))),
        );
    }

    #[test]
    fn spill_holes_keep_all_owners_until_their_last_range() {
        let intervals: Vec<_> = [
            vec![(0, 1), (6, 7)],
            vec![(2, 3), (8, 9)],
            vec![(4, 5), (10, 11)],
            vec![(7, 8)],
            vec![(9, 9)],
            vec![(12, 13)],
        ]
        .into_iter()
        .enumerate()
        .map(|(value, ranges)| Interval {
            value: Value::new(value),
            half: 0,
            ranges: ranges.into(),
            crosses_call: false,
            preserved_gprs: 0,
            forbidden_gprs: 0,
            float: false,
            vector: false,
            spill_units: 1,
        })
        .collect();
        let mut spilled: Vec<_> = intervals.iter().rev().collect();
        let mut locs = [vec![None; intervals.len()], vec![None; intervals.len()]];
        assert_eq!(
            assign_compact_spill_slots(
                &function(
                    "func @homes(i64,i64,i64,i64,i64,i64)->i64 {\nblock0(v0:i64,v1:i64,v2:i64,v3:i64,v4:i64,v5:i64):\n return v0\n}"
                ),
                &mut spilled,
                &mut locs,
                &Default::default()
            ),
            2
        );
        assert_eq!(
            locs[0],
            [0, 0, 0, 1, 1, 0].map(|home| Some(Loc::Stack(home)))
        );
    }

    #[test]
    fn spill_home_pools_preserve_widths_and_i128_halves() {
        let intervals: Vec<Interval> = [
            (0, 0, false, 0, 4),
            (0, 1, false, 0, 4),
            (1, 0, true, 0, 1),
            (2, 0, false, 5, 6),
            (3, 0, true, 2, 4),
            (4, 0, true, 4, 5),
        ]
        .into_iter()
        .map(|(value, half, vector, start, end)| Interval {
            value: Value::new(value),
            half,
            ranges: vec![(start, end)].into(),
            crosses_call: false,
            preserved_gprs: 0,
            forbidden_gprs: 0,
            float: vector,
            vector,
            spill_units: if vector { 2 } else { 1 },
        })
        .collect();
        let fast: Vec<_> = intervals
            .iter()
            .map(|iv| FastInterval {
                value: iv.value,
                half: iv.half,
                ranges: [(iv.start(), iv.end())],
                crosses_call: iv.crosses_call,
                preserved_gprs: iv.preserved_gprs,
                forbidden_gprs: 0,
                float: iv.float,
                vector: iv.vector,
                spill_units: iv.spill_units,
            })
            .collect();
        let mut full_spilled: Vec<_> = intervals.iter().rev().collect();
        let mut fast_spilled: Vec<_> = fast.iter().rev().collect();
        let mut full_locs = [vec![None; 5], vec![None; 5]];
        let mut fast_locs = full_locs.clone();
        assert_eq!(assign_spill_slots(&mut full_spilled, &mut full_locs), 6);
        assert_eq!(assign_spill_slots(&mut fast_spilled, &mut fast_locs), 6);
        assert_eq!(full_locs, fast_locs);
        assert_eq!(
            full_locs,
            [
                vec![
                    Some(Loc::Stack(0)),
                    Some(Loc::Stack(2)),
                    Some(Loc::Stack(0)),
                    Some(Loc::Stack(2)),
                    Some(Loc::Stack(4))
                ],
                vec![Some(Loc::Stack(1)), None, None, None, None],
            ]
        );
    }

    #[test]
    fn spill_occupancy_is_inline_until_slot_64() {
        let mut slots = SpillSlots::default();
        for expected in 0..64 {
            assert_eq!(slots.assign(0, 0), expected);
        }
        assert_eq!(slots.occupied_tail.capacity(), 0);
        // All 64 expire, and reusing them still needs no overflow allocation.
        for expected in 0..64 {
            assert_eq!(slots.assign(1, 1), expected);
        }
        assert_eq!(slots.occupied_tail.capacity(), 0);
        assert_eq!(slots.assign(1, 1), 64);
        assert_eq!(slots.occupied_tail, [1]);
        assert_eq!(slots.assign(2, 2), 0);
        assert_eq!(slots.occupied_tail, [0]);
    }

    #[test]
    fn callee_saved_discovery_matches_sorted_unique_locations() {
        let locs = [
            vec![
                Some(Loc::Reg(255)),
                Some(Loc::Reg(64)),
                Some(Loc::FReg(64)),
                None,
            ],
            vec![
                Some(Loc::Reg(64)),
                Some(Loc::FReg(255)),
                Some(Loc::Stack(64)),
                Some(Loc::Reg(7)),
            ],
        ];
        let alloc = baseline_allocation(
            Vec::new(),
            locs.clone(),
            65,
            &Pools {
                caller_saved: &[],
                callee_saved: &[255, 7, 64, 64, 0],
                float_caller_saved: &[],
                float_callee_saved: &[255, 64, 255, 0],
            },
        );
        assert_eq!(alloc.locs, locs);
        assert_eq!(alloc.callee_saved_used, [7, 64, 255]);
        assert_eq!(alloc.float_callee_saved_used, [64, 255]);
    }

    const LOOP: &str = "
        func @f(i64, i64) -> i64 {
        block0(v0: i64, v1: i64):
            v2 = iconst.i64 0
            jump block1(v2)
        block1(v3: i64):
            v4 = iadd v3, v1
            v5 = icmp.ult v4, v0
            brif v5, block1(v4), block2
        block2:
            return v4
        }";

    #[test]
    fn loop_liveness() {
        let func = function(LOOP);
        let cfg = ControlFlowGraph::compute(&func);
        let order = DominatorTree::compute(&func, &cfg).rpo().to_vec();
        let live = liveness(&func, &cfg, &order, &crate::select::Selection::default());
        let set = |vs: &[usize]| vs.iter().map(|&i| Value::new(i)).collect::<Vec<_>>();
        // v0 and v1 come round the back edge; v3 is a parameter, so it is
        // defined in block1, not live into it.
        assert_eq!(live.live_in[1], set(&[0, 1]));
        assert_eq!(live.live_out[1], set(&[0, 1, 4]));
        assert_eq!(live.live_in[2], set(&[4]));
        assert_eq!(live.live_out[2], set(&[]));
    }

    #[test]
    fn interval_covers_the_loop() {
        let func = function(LOOP);
        let ivs = intervals(&func);
        // v1's last use is the first instruction of the loop, but the next
        // iteration reads it again: it must overlap v5, defined after that
        // use, or v5 could take its register.
        let (v1, v5) = (interval(&ivs, 1), interval(&ivs, 5));
        assert!(v1.intersects(v5) && v1.covers(v5.end()), "{v1:?} vs {v5:?}");
        // A dying operand ends before the result of its last use starts, so
        // they can share a register: v3 is last read by `v4 = iadd v3, v1`.
        assert!(interval(&ivs, 3).end() < interval(&ivs, 4).start());
    }

    /// v2 is defined in block0 and used in block3; block1 and block2,
    /// laid out in between, do not need it unless they flow to block3.
    /// Only block2 does, so v2 has a hole over block1, where v3 may take
    /// its register even with a single register to hand out.
    #[test]
    fn values_share_a_register_in_a_hole() {
        let func = function(
            "
            func @f(i64, i8) -> i64 {
            block0(v0: i64, v1: i8):
                v2 = iadd v0, v0
                brif v1, block2, block1
            block1:
                v3 = iconst.i64 7
                return v3
            block2:
                jump block3
            block3:
                return v2
            }",
        );
        let ivs = intervals(&func);
        let (v2, v3) = (interval(&ivs, 2), interval(&ivs, 3));
        assert!(
            v2.ranges.len() == 2 && !v2.intersects(v3),
            "{v2:?} vs {v3:?}"
        );
        assert!(v2.start() < v3.start() && v3.end() < v2.end());
        let pools = Pools {
            caller_saved: &[9],
            callee_saved: &[],
            float_caller_saved: &[],
            float_callee_saved: &[],
        };
        let alloc = allocate(&func, &pools, |_| false, |_| false);
        assert_eq!(alloc.loc(Value::new(2)), Some(Loc::Reg(9)));
        assert_eq!(alloc.loc(Value::new(3)), Some(Loc::Reg(9)));
    }

    #[test]
    fn calls_are_crossed_only_by_values_live_on_both_sides() {
        let func = function(
            "
            func @f(i64) -> i64 {
            block0(v0: i64):
                v1 = iconst.i64 1
                v2 = call @f(v1)
                v3 = iadd v2, v0
                return v3
            }",
        );
        let ivs = intervals(&func);
        assert!(interval(&ivs, 0).crosses_call);
        assert!(!interval(&ivs, 1).crosses_call, "argument ends at the call");
        assert!(!interval(&ivs, 2).crosses_call, "result starts after it");
    }

    /// Checks the allocation of every function in every end-to-end program
    /// with a tiny register set, where most values spill: overlapping
    /// intervals never share a location, and values live across calls are
    /// never in caller-saved registers.
    #[test]
    fn allocations_respect_interference_and_calls() {
        let pools = Pools {
            caller_saved: &[9, 10],
            callee_saved: &[19, 20],
            float_caller_saved: &[19, 20],
            float_callee_saved: &[8, 9],
        };
        let is_call = |d: &InstData| {
            matches!(
                d,
                InstData::Call { .. } | InstData::CallIndirect { .. } | InstData::Intrinsic { .. }
            )
        };
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/programs");
        let mut checked = 0;
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|e| e != "keel") {
                continue;
            }
            let module = parse(&std::fs::read_to_string(&path).unwrap()).unwrap();
            for func in &module.functions {
                for target in [crate::select::Target::Aarch64, crate::select::Target::X86] {
                    let selection = crate::select::Selection::compute(func, target);
                    for tier in [
                        AllocationTier::Fast,
                        AllocationTier::Full,
                        AllocationTier::Compact,
                    ] {
                        let alloc = allocate_tier(
                            func,
                            &pools,
                            is_call,
                            |_: &InstData| false,
                            &selection,
                            tier,
                        );
                        let cfg = ControlFlowGraph::compute(func);
                        let ivs = build_intervals(
                            func,
                            &cfg,
                            &alloc.order,
                            &is_call,
                            &|_| false,
                            &selection,
                        );
                        for (i, a) in ivs.iter().enumerate() {
                            let loc = alloc.locs[a.half][a.value.index()]
                                .expect("every interval is allocated");
                            assert!(
                                match loc {
                                    Loc::Reg(_) => !a.float,
                                    Loc::FReg(_) => a.float,
                                    Loc::Stack(_) | Loc::Remat(_) => true,
                                },
                                "{}: {} is in the wrong register class: {loc:?}",
                                func.name,
                                a.value
                            );
                            if a.crosses_call {
                                assert!(
                                    !matches!(loc, Loc::Reg(r) if pools.caller_saved.contains(&r))
                                        && !matches!(loc, Loc::FReg(r) if pools.float_caller_saved.contains(&r)),
                                    "{}: {} crosses a call in {loc:?}",
                                    func.name,
                                    a.value
                                );
                            }
                            for b in &ivs[i + 1..] {
                                let overlap = a.intersects(b);
                                assert!(
                                    !overlap || alloc.locs[b.half][b.value.index()] != Some(loc),
                                    "{}: {} and {} overlap but share {loc:?}",
                                    func.name,
                                    a.value,
                                    b.value
                                );
                            }
                        }
                        checked += 1;
                    }
                }
            }
        }
        assert!(checked > 0);
    }
}

#[cfg(test)]
mod differential_tests;

#[cfg(test)]
mod transfer_tests;

#[cfg(test)]
mod call_preserves_tests;

#[cfg(test)]
mod layout_tests {
    use super::*;

    #[test]
    fn full_keeps_loop_body_adjacent_and_fast_keeps_original_order() {
        let module = keel_ir::parse(
            "func @f(i64) -> i64 {
block0(v0: i64):
 jump block1(v0)
block1(v1: i64):
 v2 = iconst.i64 0
 v3 = icmp.ugt v1, v2
 brif v3, block2, block3
block2:
 v4 = iconst.i64 1
 v5 = isub v1, v4
 jump block1(v5)
block3:
 return v1
block4:
 jump block4
}",
        )
        .unwrap();
        let func = &module.functions[0];
        keel_ir::verify_module(&module).unwrap();
        let cfg = ControlFlowGraph::compute(func);
        let (fast, _) = allocation_order(func, &cfg, AllocationTier::Fast);
        assert_eq!(fast, cfg.reverse_postorder(func));
        let (full, weights) = allocation_order(func, &cfg, AllocationTier::Full);
        assert_eq!(
            full.iter().map(|b| b.index()).collect::<Vec<_>>(),
            [0, 1, 2, 3]
        );
        assert_eq!(weights, [1, 8, 8, 1, 1]);
        let reference = liveness(func, &cfg, &fast, &crate::select::Selection::default());
        let actual = liveness(func, &cfg, &full, &crate::select::Selection::default());
        for block in func.blocks() {
            assert_eq!(
                reference.live_in[block.index()],
                actual.live_in[block.index()]
            );
            assert_eq!(
                reference.live_out[block.index()],
                actual.live_out[block.index()]
            );
        }
    }

    #[test]
    fn unread_entry_parameters_have_no_location() {
        let module = keel_ir::parse(
            "func @f(i64,i64) -> i64 {
block0(v0: i64,v1: i64):
 v2 = iadd v0,v0
 return v2
}",
        )
        .unwrap();
        let func = &module.functions[0];
        let mut all_read = func.clone();
        let add = all_read.block_insts(all_read.entry_block().unwrap())[0];
        *all_read.inst_data_mut(add) = InstData::Binary {
            op: keel_ir::BinaryOp::Iadd,
            args: [Value::new(0), Value::new(1)],
        };
        for tier in [AllocationTier::Fast, AllocationTier::Full] {
            let allocate = |f| {
                allocate_tier(
                    f,
                    &crate::aarch64::REGISTERS,
                    |_| false,
                    |_| false,
                    &crate::select::Selection::default(),
                    tier,
                )
            };
            let one_read = allocate(func);
            assert!(one_read.loc(Value::new(0)).is_some());
            assert!(one_read.loc(Value::new(1)).is_none());
            let two_read = allocate(&all_read);
            assert!(two_read.loc(Value::new(0)).is_some());
            assert!(two_read.loc(Value::new(1)).is_some());
        }
    }

    #[test]
    fn fast_tier_honors_forbidden_gprs() {
        let module = keel_ir::parse(
            "func @f(i64, i64) -> i64 {
block0(v0: i64, v1: i64):
 v2 = iadd v0, v1
 v3 = iadd v2, v0
 return v3
}",
        )
        .unwrap();
        let func = &module.functions[0];
        let block = func.entry_block().unwrap();
        let insts = func.block_insts(block);
        let mut selection = crate::select::Selection::default();
        selection.default_gpr_effect = 1 << 2;
        selection.declare_gpr_effect(insts[0], 1 << 2);
        selection.declare_gpr_effect(insts[1], 0);
        selection.declare_gpr_effect(insts[2], 0);
        let pools = Pools {
            caller_saved: &[2, 6],
            callee_saved: &[],
            float_caller_saved: &[],
            float_callee_saved: &[],
        };
        let alloc = allocate_tier(
            func,
            &pools,
            |_| false,
            |_| false,
            &selection,
            AllocationTier::Fast,
        );
        // v0, v1, and v2 all overlap insts[0] which clobbers register 2.
        for v in [0, 1, 2] {
            assert_ne!(
                alloc.loc(Value::new(v)),
                Some(Loc::Reg(2)),
                "v{v} must not be assigned forbidden register 2"
            );
        }
    }
}
