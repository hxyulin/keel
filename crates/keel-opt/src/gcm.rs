//! Global code motion (Click, "Global Code Motion / Global Value Numbering",
//! 1995): the scheduler for floating instructions.
//!
//! Pinned instructions stay put. Each pure instruction may legally go
//! anywhere between two blocks on the dominator tree:
//!
//! - **early**: the deepest block defining one of its operands. Anything
//!   higher would come before an operand exists.
//! - **late**: the common dominator of the blocks that use it. Anything
//!   lower would miss a use.
//!
//! Every block on the dominator-tree path from late up to early is
//! correct; GCM picks the one in the fewest loops, and among those the
//! latest, so a computation leaves loops when it can, and otherwise moves
//! into the branch that needs it, off the paths that do not. Long loops keep
//! the computations of their conditional blocks (`LONG_LOOP`).
//!
//! An instruction whose block does not change keeps its place: the order
//! within a block is already valid, and moving each instruction to just
//! before its use lengthens the lives of its operands instead (a chain of
//! `select`s sinking to the end of a function keeps every condition alive
//! across everything in between). An instruction that changes block goes
//! just before its first use there, or before the terminator.
//!
//! An address plus a constant offset stays in the loops of its users:
//! recomputing it is cheap, while keeping hundreds of them live across an
//! interpreter loop makes the allocator spill them. When the base pointer
//! stays put, each load and store of the address also gets its own copy,
//! which selection folds into the access, unless another user in the same
//! block needs the address anyway.
//!
//! Instructions without operands (constants, symbol and stack addresses)
//! are *rematerialized* instead: each block that uses one gets its own copy
//! just before its first use there. Recomputing one costs an instruction or
//! two; keeping one value alive from the top of the function, or across a
//! loop, costs a register the whole way, and GVN merges every `iconst 1` in
//! a function into one. (A register allocator that rematerializes would do
//! this better, at the point where it actually runs out of registers.)
//! The regular pass keeps existing stack addresses in functions with many
//! stack slots, where copying addresses to every user block can change
//! allocation across thousands of stack accesses.
//!
//! Users are placed before the instructions they use, so "first use" is
//! already final when an instruction is placed. Pure instructions cannot
//! trap, so running one on a path that did not run it before (hoisting out
//! of a loop that runs zero times) is harmless.

use crate::scratch::Scratch;
use keel_ir::{
    BinaryOp, Block, ConvertOp, EntityRef, Function, InsertPoint, Inst, InstData, Type, Value,
    ValueDef,
};

/// No instruction or block, in the dense per-instruction arrays below.
const NONE: u32 = u32::MAX;
const LARGE_STACK_SLOT_COUNT: usize = 512;
/// A hoisted value holds a register through the whole loop, and in a loop of
/// more instructions than this, such as an interpreter's, the allocator often
/// spills it. `gcm-balanced` hoists nothing out of such a loop. `gcm` hoists
/// only from blocks that every iteration runs: a handler's expression would
/// cost work and a spill on each entry, for a path that may not run.
const LONG_LOOP: u32 = 64;

#[derive(Clone, Copy)]
enum Policy {
    General,
    Balanced,
    Size,
    NativeSize,
    X86Size,
    X86SizeDispatch,
    ArmSizeDispatch,
}

pub(crate) fn observes_x86_flags(data: &InstData) -> bool {
    matches!(data, InstData::X86RflagsRegion { .. })
        || matches!(data, InstData::Intrinsic { id, .. }
            if matches!(id, keel_ir::Intrinsic::X86RflagsRead | keel_ir::Intrinsic::X86RflagsSwap)
                || id.x86_string_port_io().is_some_and(|(_, _, _, owned)| owned))
}

pub fn run(func: &mut Function) -> bool {
    run_with_policy(func, Policy::General)
}

pub fn run_balanced(func: &mut Function) -> bool {
    run_with_policy(func, Policy::Balanced)
}

pub fn run_size(func: &mut Function) -> bool {
    run_with_policy(func, Policy::Size)
}

pub(crate) fn run_size_for_target(func: &mut Function, target: crate::VectorTarget) -> bool {
    use crate::VectorTarget;

    let policy = match target {
        VectorTarget::Portable => Policy::Size,
        VectorTarget::X86Sse2 if crate::has_wide_dispatch(func) => Policy::X86SizeDispatch,
        VectorTarget::X86Sse2 => Policy::X86Size,
        VectorTarget::Aarch64Neon if crate::has_wide_dispatch(func) => Policy::ArmSizeDispatch,
        VectorTarget::Aarch64Neon => Policy::NativeSize,
    };
    run_with_policy(func, policy)
}

/// Prepare compact x86 instructions after the last stack cleanup.
pub(crate) fn run_x86_size_local(func: &mut Function) -> bool {
    if func.debug_loc.is_some()
        || !func.debug_vars.is_empty()
        || func.layout_insts().any(|(_, i)| {
            let data = func.inst_data(i);
            matches!(data, InstData::InlineAsm { .. }) || observes_x86_flags(data)
        })
    {
        return false;
    }
    let mut uses = Scratch::filled(func.num_values(), 0u32);
    for (_, inst) in func.layout_insts() {
        func.inst_data(inst).for_each_operand(|v| {
            let count = &mut uses[func.resolve(v).index()];
            *count = count.saturating_add(1);
        });
    }
    let guarded = zero_extend_guarded_differences(func, &uses);
    let reassociated = reassociate_size_adds(func, &uses);
    let split = split_read_write_offsets(func, &uses);
    let scaled = combine_scaled_fields(func, &uses);
    guarded || reassociated || split || scaled
}

/// An x86 i32 subtraction already clears the high half. Both extensions of
/// a negative difference exceed any nonnegative i32 bound when compared as
/// unsigned i64. On the in-range edge the extensions therefore agree.
fn zero_extend_guarded_differences(func: &mut Function, uses: &[u32]) -> bool {
    use crate::ir_match::{binary_args, def, int_const};
    use keel_ir::{IntCC, dominators::ControlFlowGraph};

    let mut cfg = None;
    let mut folds = Scratch::new();
    for block in func.blocks() {
        let Some(&branch) = func.block_insts(block).last() else {
            continue;
        };
        let InstData::Brif { cond, dests } = func.inst_data(branch) else {
            continue;
        };
        let Some(compare) = def(func, *cond) else {
            continue;
        };
        let InstData::Icmp {
            cond,
            args: [value, bound],
        } = *func.inst_data(compare)
        else {
            continue;
        };
        let inside = match cond {
            IntCC::Ult | IntCC::Ule => dests[0].block,
            IntCC::Ugt | IntCC::Uge => dests[1].block,
            _ => continue,
        };
        let value = func.resolve(value);
        if uses[value.index()] != 2
            || func.inst_block(compare) != block
            || !matches!(int_const(func, bound), Some(0..=0x7fff_ffff))
        {
            continue;
        }
        let Some(ext) = def(func, value) else {
            continue;
        };
        let InstData::Convert {
            op: ConvertOp::Sext,
            ty: Type::I64,
            arg,
        } = *func.inst_data(ext)
        else {
            continue;
        };
        if func.value_type(arg) != Type::I32
            || binary_args(func, arg, BinaryOp::Isub).is_none()
            || func.inst_block(ext) != block
            || inside == block
            || Some(inside) == func.entry_block()
            || dests[0].block == dests[1].block
            || cfg
                .get_or_insert_with(|| ControlFlowGraph::compute(func))
                .preds(inside)
                != [block]
        {
            continue;
        }
        // The other use must be reached exclusively through the passing edge.
        // Each such successor is scanned at most once.
        if func.block_insts(inside).iter().any(|&inst| {
            let mut found = false;
            func.inst_data(inst)
                .for_each_operand(|v| found |= func.resolve(v) == value);
            found
        }) {
            folds.push(ext);
        }
    }
    for &ext in &*folds {
        let InstData::Convert { op, .. } = func.inst_data_mut(ext) else {
            unreachable!()
        };
        *op = ConvertOp::Uext;
    }
    !folds.is_empty()
}

/// Move a scaled unsigned field extraction to i32 when the mask keeps the
/// entire scaled value. The final zero extension can then use the i32 result.
fn combine_scaled_fields(func: &mut Function, uses: &[u32]) -> bool {
    let definition = |value| match func.value_def(func.resolve(value)) {
        ValueDef::Result(inst, _) => Some(func.inst_data(inst)),
        _ => None,
    };
    let constant = |value| match definition(value)? {
        InstData::Iconst { imm, .. } => Some(*imm),
        _ => None,
    };
    let single_use = |v| uses.get(func.resolve(v).index()) == Some(&1);
    let mut folds = Vec::new();
    for (_, inst) in func.layout_insts() {
        let InstData::Binary {
            op: BinaryOp::Shl,
            args: [extended, scale],
        } = *func.inst_data(inst)
        else {
            continue;
        };
        // Smaller scales can already fold into an x86 address or LEA.
        let Some(scale @ 4..=31) = constant(scale) else {
            continue;
        };
        let Some(&InstData::Convert {
            op: ConvertOp::Uext | ConvertOp::Sext,
            ty: Type::I64,
            arg: field,
        }) = definition(extended)
        else {
            continue;
        };
        if func.value_type(field) != Type::I32 || !single_use(extended) {
            continue;
        }
        // A zero test can use the scaled field too, provided the mask
        // check below proves that scaling cannot discard a set bit.
        let guard = if single_use(field) {
            None
        } else {
            let Some(def) = crate::ir_match::def(func, field) else {
                continue;
            };
            let branch = *func.block_insts(func.inst_block(def)).last().unwrap();
            if uses.get(func.resolve(field).index()) != Some(&2)
                || !matches!(func.inst_data(branch), InstData::Brif { cond, .. }
                    if func.resolve(*cond) == func.resolve(field))
            {
                continue;
            }
            Some((def, branch))
        };
        let (shift, mask) = if let Some(&InstData::Binary {
            op: BinaryOp::And,
            args: [a, b],
        }) = definition(field)
        {
            if let Some(mask) = constant(b) {
                (a, mask as u32)
            } else if let Some(mask) = constant(a) {
                (b, mask as u32)
            } else {
                continue;
            }
        } else {
            (field, u32::MAX)
        };
        let Some(&InstData::Binary {
            op: BinaryOp::Ushr,
            args: [input, start],
        }) = definition(shift)
        else {
            continue;
        };
        let Some(start @ 1..=31) = constant(start) else {
            continue;
        };
        if shift != field && !single_use(shift) {
            continue;
        }
        let mask = u64::from(mask & (u32::MAX >> start)) << scale;
        let Ok(mask) = u32::try_from(mask) else {
            continue;
        };
        folds.push((inst, func.resolve(input), start - scale, mask, guard));
    }
    for &(inst, input, shift, mask, guard) in &folds {
        // The shift can be in a successor of the guard. Keep the new
        // extraction at the original field definition in that case.
        let before = guard.map_or(inst, |(def, _)| def);
        let mut insert = |data| {
            let inst = func.insert_inst(InsertPoint::Before(before), data);
            func.first_result(inst)
        };
        let field = if shift == 0 {
            input
        } else {
            let bits = insert(InstData::Iconst {
                ty: Type::I32,
                imm: shift.abs(),
            });
            insert(InstData::Binary {
                op: if shift > 0 {
                    BinaryOp::Ushr
                } else {
                    BinaryOp::Shl
                },
                args: [input, bits],
            })
        };
        let mask = insert(InstData::iconst(Type::I32, i64::from(mask)));
        let arg = insert(InstData::Binary {
            op: BinaryOp::And,
            args: [field, mask],
        });
        if let Some((_, branch)) = guard {
            let InstData::Brif { cond, .. } = func.inst_data_mut(branch) else {
                unreachable!()
            };
            *cond = arg;
        }
        func.replace_inst(
            inst,
            InstData::Convert {
                op: ConvertOp::Uext,
                ty: Type::I64,
                arg,
            },
        );
    }
    if folds.is_empty() {
        return false;
    }
    crate::dce::run(func);
    true
}

/// Leave a long-lived load on the outer add. The inner sum can stay in a
/// register or use LEA, and the outer add can read a spill directly.
fn reassociate_size_adds(func: &mut Function, uses: &[u32]) -> bool {
    let mut pairs = Vec::new();
    for block in func.blocks() {
        for adjacent in func.block_insts(block).windows(2) {
            let [inner, outer] = [adjacent[0], adjacent[1]];
            let (
                InstData::Binary {
                    op: BinaryOp::Iadd,
                    args: addends,
                },
                InstData::Binary {
                    op: BinaryOp::Iadd,
                    args: outer_addends,
                },
            ) = (func.inst_data(inner), func.inst_data(outer))
            else {
                continue;
            };
            let subtotal = func.first_result(inner);
            if uses[subtotal.index()] != 1 || func.value_type(subtotal) != Type::I32 {
                continue;
            }
            let [lhs, rhs] = outer_addends.map(|v| func.resolve(v));
            let accumulator = if lhs == subtotal {
                rhs
            } else if rhs == subtotal {
                lhs
            } else {
                continue;
            };
            let local = |v| matches!(func.value_def(v), ValueDef::Result(i, _) if func.inst_block(i) == block);
            if !local(accumulator) {
                continue;
            }
            for order in [[0, 1], [1, 0]] {
                let [load, local_addend] = order.map(|index| func.resolve(addends[index]));
                if uses[load.index()] >= 4
                    && local(local_addend)
                    && matches!(func.value_def(load), ValueDef::Result(i, _)
                        if func.inst_block(i) != block
                            && matches!(func.inst_data(i), InstData::Load { .. }))
                {
                    pairs.push((inner, outer, [accumulator, local_addend], [subtotal, load]));
                    break;
                }
            }
        }
    }
    // Neighboring sums can share an instruction. Keep the first pair and
    // leave the following pair alone, since its original inputs have changed.
    let mut last = None;
    for &(inner, outer, first, second) in &pairs {
        if Some(inner) == last {
            continue;
        }
        func.replace_inst(
            inner,
            InstData::Binary {
                op: BinaryOp::Iadd,
                args: first,
            },
        );
        func.replace_inst(
            outer,
            InstData::Binary {
                op: BinaryOp::Iadd,
                args: second,
            },
        );
        last = Some(outer);
    }
    last.is_some()
}

/// Each access can encode an eight-bit offset. Give the write its own
/// address so selection can remove the shared LEA and its live result.
fn split_read_write_offsets(func: &mut Function, uses: &[u32]) -> bool {
    if func
        .layout_insts()
        .any(|(_, i)| func.inst_data(i).call_args().is_some())
    {
        return false;
    }
    let mut reads = keel_ir::fxhash::FxHashMap::default();
    let mut pairs = Vec::new();
    for (block, inst) in func.layout_insts() {
        let (addr, store) = match *func.inst_data(inst) {
            InstData::Load {
                addr,
                ty: Type::I32 | Type::I64,
                flags,
            } if !flags.volatile => (addr, false),
            InstData::Store { addr, value, flags }
                if !flags.volatile
                    && matches!(func.value_type(func.resolve(value)), Type::I32 | Type::I64) =>
            {
                (addr, true)
            }
            _ => continue,
        };
        let addr = func.resolve(addr);
        if uses[addr.index()] != 2 {
            continue;
        }
        if !store {
            reads.insert(addr, block);
        } else if reads.get(&addr) == Some(&block)
            && let ValueDef::Result(def, _) = func.value_def(addr)
            && func.inst_block(def) == block
            && let Some(offset) = constant_offset(func, def)
            && let InstData::Iconst { imm, .. } = *func.inst_data(offset)
            && i8::try_from(imm).is_ok()
        {
            pairs.push((inst, def));
        }
    }
    for (store, address) in &pairs {
        let address = func.insert_inst(
            InsertPoint::Before(*store),
            func.inst_data(*address).clone(),
        );
        let address_value = func.first_result(address);
        func.set_inst_loc(address, func.inst_loc(*store));
        func.set_mem_addr(*store, address_value);
    }
    !pairs.is_empty()
}

fn run_with_policy(func: &mut Function, policy: Policy) -> bool {
    let balanced = matches!(policy, Policy::Balanced);
    let size = !balanced && !matches!(policy, Policy::General);
    let preserve_branches = size || balanced;
    let native_size = matches!(
        policy,
        Policy::NativeSize | Policy::X86Size | Policy::X86SizeDispatch
    );
    let keep_stack_addresses = !size && func.num_stack_slots() >= LARGE_STACK_SLOT_COUNT;
    // Within one block only splitting a constant address across several
    // memory accesses can change placement. No dominator walk is needed
    // for a straight-line function without such an address.
    if func.blocks().nth(1).is_none()
        && !func
            .layout_insts()
            .any(|(_, i)| constant_offset(func, i).is_some())
    {
        return false;
    }
    let mut owned_x87 = false;
    for (_, i) in func.layout_insts() {
        let data = func.inst_data(i);
        // Moving arithmetic across an observation can change machine FLAGS.
        if observes_x86_flags(data) {
            return false;
        }
        // Legacy FLDENV/FRSTOR may own all eight x87 slots. Moving F80
        // operations into the interval can overflow the hardware stack.
        owned_x87 |= matches!(data, InstData::Intrinsic { id, .. }
            if id.x86_legacy_x87_image().is_some() || id.x86_owned_x87_stack().is_some());
    }
    let analysis = crate::analysis::get(func);
    let domtree = &analysis.dom;
    // Native Size always chooses the latest common dominator. It needs
    // no loop information and no earliest placement to bound hoisting.
    let loops = (!native_size).then(|| analysis.loops(func));
    let mut loop_size = Scratch::new();
    let mut every_iteration = Scratch::new();
    let mut dom_depth = Scratch::new();
    let mut shallower = Scratch::new();
    if let Some(loops) = loops {
        if !size {
            // Instructions in the innermost loop around each block, and
            // whether each of its iterations runs the block.
            loop_size.resize(func.num_blocks(), 0);
            every_iteration.resize(func.num_blocks(), true);
            for l in loops.loops() {
                let size: usize = l.blocks.iter().map(|&b| func.block_insts(b).len()).sum();
                let latch = l
                    .latches
                    .iter()
                    .copied()
                    .reduce(|a, b| domtree.common_dominator(a, b))
                    .expect("a loop has a latch");
                for &block in l.blocks {
                    loop_size[block.index()] = u32::try_from(size).unwrap_or(u32::MAX);
                    every_iteration[block.index()] = domtree.dominates(block, latch);
                }
            }
        }
        dom_depth.resize(func.num_blocks(), 0u32);
        // The nearest dominator of each loop block that is in fewer loops.
        shallower.resize(func.num_blocks(), NONE);
        for &block in &domtree.rpo()[1..] {
            let mut idom = domtree.idom(block).expect("reachable non-entry block");
            dom_depth[block.index()] = dom_depth[idom.index()] + 1;
            let depth = loops.depth(block);
            if depth != 0 {
                while loops.depth(idom) >= depth {
                    match shallower[idom.index()] {
                        // Only a loop around the entry has no such block.
                        NONE => break,
                        up => idom = Block::new(up as usize),
                    }
                }
                if loops.depth(idom) < depth {
                    shallower[block.index()] = idom.index() as u32;
                }
            }
        }
    }
    // Assign each dominator subtree a contiguous preorder interval. RPO
    // visits parents before children. Count descendants in reverse, then
    // hand each child its interval from its parent's next free position.
    // This avoids building child lists and a separate DFS stack.
    let mut pre = Scratch::filled(func.num_blocks(), 0u32);
    let mut end = Scratch::filled(func.num_blocks(), 1u32);
    let descendants = &domtree.rpo()[1..];
    for &block in descendants.iter().rev() {
        let parent = domtree.idom(block).unwrap();
        let size = end[block.index()];
        end[parent.index()] += size;
    }
    end[domtree.rpo()[0].index()] = 1;
    for &block in descendants {
        let parent = domtree.idom(block).unwrap();
        let start = end[parent.index()];
        let size = end[block.index()];
        end[parent.index()] += size;
        pre[block.index()] = start;
        end[block.index()] = start + 1;
    }
    let dominates = |a: Block, b: Block| (pre[a.index()]..end[a.index()]).contains(&pre[b.index()]);

    let layout: usize = func.layout_insts().count();
    let mut floating: Scratch<Inst> = Scratch::new();
    floating.reserve(layout);
    // Forward chains of distinct users in RPO. Appending at the tail
    // preserves first-use order without a second copy of the use lists.
    let mut uses = crate::user_lists::UserLists::new(func.num_values(), 2 * layout);
    // A floating instruction's earliest block, or NONE for a pinned one.
    // RPO visits definitions first, so collect this with the use lists.
    let mut early = Scratch::filled(func.num_insts(), NONE);
    let mut leaf: Scratch<bool> = Scratch::new();
    leaf.reserve(layout);
    for &block in domtree.rpo() {
        for &inst in func.block_insts(block) {
            let data = func.inst_data(inst);
            let f80 = owned_x87 && {
                let mut found = func
                    .inst_results(inst)
                    .iter()
                    .any(|&v| func.value_type(v) == keel_ir::Type::F80);
                data.for_each_operand(|v| {
                    found |= func.value_type(func.resolve(v)) == keel_ir::Type::F80
                });
                found
            };
            let movable = !data.is_pinned()
                && !f80
                && !(keep_stack_addresses && matches!(data, InstData::StackAddr { .. }));
            let mut first = domtree.rpo()[0];
            let mut has_operands = false;
            data.for_each_operand(|v| {
                let v = func.resolve(v);
                has_operands = true;
                if movable && !native_size {
                    let def_block = match func.value_def(v) {
                        ValueDef::Param(b, _) => b,
                        ValueDef::Result(def, _) => match (early[def.index()], func.inst_data(def))
                        {
                            // An invoke's results exist only once it returns normally.
                            (NONE, InstData::Invoke { dests, .. }) => dests[0].block,
                            (NONE, _) => func.inst_block(def),
                            (b, _) => Block::new(b as usize),
                        },
                        ValueDef::Alias(_) => unreachable!("resolved"),
                    };
                    if dom_depth[def_block.index()] > dom_depth[first.index()] {
                        first = def_block;
                    }
                }
                // Repeated operands only repeat the last user.
                if uses.last(v) != Some(inst) {
                    uses.push(v, inst);
                }
            });
            if movable {
                floating.push(inst);
                early[inst.index()] = first.index() as u32;
                leaf.push(!has_operands);
            }
        }
    }

    // Late placement and the final choice, users first.
    let mut changed = false;
    // Generation markers avoid allocating or clearing a membership set for
    // every instruction. Each producer is its own unique generation.
    let mut membership = Scratch::filled(func.num_insts(), NONE);
    let mut groups = Groups {
        slot: vec![(NONE, 0); func.num_blocks()],
        blocks: Vec::new(),
        members: Vec::new(),
    };
    let mut inst_users: Scratch<Inst> = Scratch::new();
    // Blocks holding a user other than a load or store of the producer's
    // address, marked with the producer like `membership`.
    let mut marks = Scratch::filled(func.num_blocks(), NONE);
    for (&inst, &leaf) in floating.iter().zip(&leaf).rev() {
        // The users of all its results (`*_overflow` has two).
        inst_users.clear();
        let results = func.inst_results(inst);
        for &result in results {
            for user in uses.get(result) {
                if membership[user.index()] != inst.index() as u32 {
                    membership[user.index()] = inst.index() as u32;
                    inst_users.push(user);
                }
            }
        }
        // Unused: leave it for DCE.
        if inst_users.is_empty() {
            continue;
        }
        if leaf {
            if keep_shared_x86_integer(func, inst, &inst_users, policy) {
                continue;
            }
            // Recreating a symbol address in multiple blocks can repeat a
            // relocation and a multi-instruction address sequence.
            if native_size
                && matches!(func.inst_data(inst), InstData::SymbolAddr { .. })
                && inst_users
                    .iter()
                    .any(|&user| func.inst_block(user) != func.inst_block(inst))
            {
                continue;
            }
            let home = func.inst_block(inst);
            if balanced
                && costly_constant(func, inst)
                && inst_users
                    .iter()
                    .all(|&user| dominates(home, func.inst_block(user)))
            {
                continue;
            }
            changed |= rematerialize(func, inst, &inst_users, &mut groups, preserve_branches);
            continue;
        }

        let offset = constant_offset(func, inst);
        if let Some(offset) = offset
            && fixed_base(func, inst, &early)
            && match policy {
                // A shared base amortizes its disp32 on x86. On Arm it
                // can also expose adjacent accesses to paired lowering.
                Policy::X86SizeDispatch => matches!(
                    func.inst_data(offset),
                    InstData::Iconst { imm, .. } if i8::try_from(*imm).is_ok()
                ),
                Policy::ArmSizeDispatch => inst_users.len() <= 2,
                _ => true,
            }
        {
            changed |= split_accesses(func, inst, offset, &mut inst_users, &mut marks);
        }
        // Recomputing the address is free only where accesses fold the offset.
        let offset = offset.filter(|&offset| {
            let InstData::Iconst { imm, .. } = *func.inst_data(offset) else {
                unreachable!("an iconst")
            };
            let address = func.first_result(inst);
            !balanced
                || inst_users
                    .iter()
                    .all(|&user| folds_offset(func, user, address, imm))
        });
        let mut late = func.inst_block(inst_users[0]);
        for &user in &inst_users[1..] {
            let b = func.inst_block(user);
            if !dominates(late, b) {
                late = domtree.common_dominator(late, b);
            }
        }
        let early = Block::new(early[inst.index()] as usize);

        let mut best = late;
        // Only a strictly shallower block replaces `best`. A constant offset
        // stays in its users' loops. Native Size also keeps other expressions at
        // their latest common dominator to reduce cross-iteration live ranges.
        while !native_size && offset.is_none() && shallower[best.index()] != NONE {
            let up = Block::new(shallower[best.index()] as usize);
            if dom_depth[up.index()] < dom_depth[early.index()]
                || !size
                    && loop_size[best.index()] > LONG_LOOP
                    && (balanced || !every_iteration[best.index()])
            {
                break;
            }
            best = up;
        }

        let home = func.inst_block(inst);
        // Balanced only moves instructions out of loops. Sinking one past a
        // branch often passes just a loop's exit test, which saves no work and
        // made lz4 compression slower.
        if best == home || balanced && loops.is_some_and(|l| l.depth(best) >= l.depth(home)) {
            continue;
        }
        let at = match first_user(func, best, inst_users.iter().copied()) {
            Some(user) => InsertPoint::Before(user),
            None => InsertPoint::Before(*func.block_insts(best).last().unwrap()),
        };
        func.move_inst(inst, at);
        changed = true;
    }
    changed
}

/// Whether computing the constant takes several instructions or a load on some
/// target.
fn costly_constant(func: &Function, inst: Inst) -> bool {
    match *func.inst_data(inst) {
        InstData::Iconst { imm, .. } => u16::try_from(imm.max(!imm)).is_err(),
        InstData::Fconst { .. } => true,
        _ => false,
    }
}

fn keep_shared_x86_integer(func: &Function, inst: Inst, users: &[Inst], policy: Policy) -> bool {
    if !matches!(policy, Policy::X86Size | Policy::X86SizeDispatch) {
        return false;
    }
    let InstData::Iconst { ty, imm } = *func.inst_data(inst) else {
        return false;
    };
    // Large i64 literals need a full-width movabs. Keep ordinary constants
    // close to their uses to avoid extending live ranges across loops.
    ty == Type::I64
        && (imm < i64::from(i32::MIN) || imm > i64::from(u32::MAX))
        && users[1..]
            .iter()
            .any(|&user| func.inst_block(user) != func.inst_block(users[0]))
}

/// The `iconst` offset of `inst`, if it is a `ptradd` of one. GCM keeps such
/// an address in the loops of its users. Selection folds the offset into a
/// load or store, so recomputing it there is free, and elsewhere it costs an
/// add. Hoisting it would keep one more pointer live across the loop (and its
/// calls), which the allocator often spills and reloads at every use.
fn constant_offset(func: &Function, inst: Inst) -> Option<Inst> {
    let InstData::Binary {
        op: BinaryOp::Ptradd,
        args,
    } = *func.inst_data(inst)
    else {
        return None;
    };
    let ValueDef::Result(offset, _) = func.value_def(func.resolve(args[1])) else {
        return None;
    };
    matches!(func.inst_data(offset), InstData::Iconst { .. }).then_some(offset)
}

/// Whether the base of `ptradd` `inst` is a parameter or a pinned
/// instruction's result. GCM does not move it, so it dominates every user of
/// `inst`, and copies of `inst` placed there.
fn fixed_base(func: &Function, inst: Inst, early: &[u32]) -> bool {
    let InstData::Binary { args, .. } = *func.inst_data(inst) else {
        unreachable!("a ptradd")
    };
    match func.value_def(func.resolve(args[0])) {
        ValueDef::Param(..) => true,
        ValueDef::Result(base, _) => early[base.index()] == NONE,
        ValueDef::Alias(_) => unreachable!("resolved"),
    }
}

/// Whether `user` loads or stores at most 8 bytes at `address`, without
/// storing `address` itself, and every backend folds constant offset `k` into
/// the access. AArch64 needs a non-negative multiple of the access size, below
/// 4096 times it. It also folds -256 to 255, but splitting those saved nothing.
fn folds_offset(func: &Function, user: Inst, address: Value, k: i64) -> bool {
    let (ty, addr) = match *func.inst_data(user) {
        InstData::Load { ty, addr, .. } => (ty, addr),
        InstData::Store { value, addr, .. } if func.resolve(value) != address => {
            (func.value_type(func.resolve(value)), addr)
        }
        _ => return false,
    };
    let size = match ty {
        Type::Ptr => Some(8),
        Type::Vector(_) => None,
        _ => ty.bytes().filter(|&size| size <= 8),
    };
    func.resolve(addr) == address
        && size.is_some_and(|size| {
            let size = i64::from(size);
            k >= 0 && k % size == 0 && k / size < 4096
        })
}

/// Gives loads and stores among `users` of `inst`, a `ptradd` of constant
/// `offset`, their own copy of both, just before the access and with its
/// location. Every backend folds the offset into the single use of a `ptradd`
/// in the same block, on the same line. An access in a block with another
/// user of `inst` keeps `inst`: it is computed there anyway, and a copy would
/// only lengthen the base's life. With no other users, `inst` keeps one access,
/// in its own block if it has one there. Removes the copied accesses from
/// `users`, and returns whether there were any.
fn split_accesses(
    func: &mut Function,
    inst: Inst,
    offset: Inst,
    users: &mut Scratch<Inst>,
    marks: &mut [u32],
) -> bool {
    let address = func.first_result(inst);
    let InstData::Iconst { imm: k, .. } = *func.inst_data(offset) else {
        unreachable!("an iconst")
    };
    let producer = inst.index() as u32;
    for &user in users.iter() {
        if !folds_offset(func, user, address, k) {
            marks[func.inst_block(user).index()] = producer;
        }
    }
    let alone = |func: &Function, user: Inst| {
        marks[func.inst_block(user).index()] != producer && folds_offset(func, user, address, k)
    };
    let accesses = users.iter().filter(|&&user| alone(func, user)).count();
    let home = func.inst_block(inst);
    let kept = (accesses == users.len()).then(|| {
        users
            .iter()
            .copied()
            .find(|&user| func.inst_block(user) == home)
            .unwrap_or(users[0])
    });
    if accesses == usize::from(kept.is_some()) {
        return false;
    }
    let InstData::Binary { args, .. } = *func.inst_data(inst) else {
        unreachable!("a ptradd")
    };
    let constant = func.inst_data(offset).clone();
    users.retain(|&user| {
        if Some(user) == kept || !alone(func, user) {
            return true;
        }
        let loc = func.inst_loc(user);
        let k = func.insert_inst(InsertPoint::Before(user), constant.clone());
        func.set_inst_loc(k, loc);
        let k = func.first_result(k);
        let copy = func.insert_inst(
            InsertPoint::Before(user),
            InstData::Binary {
                op: BinaryOp::Ptradd,
                args: [args[0], k],
            },
        );
        func.set_inst_loc(copy, loc);
        let copy = func.first_result(copy);
        func.set_mem_addr(user, copy);
        false
    });
    true
}

/// Gives each block using operand-free `inst` its own copy, just before the
/// first use in that block. `inst` itself serves its own block if it has
/// users there, or else the first user block.
/// Scratch for grouping a constant's users by block, reused across calls.
struct Groups {
    /// Per block: the producer that last grouped it, and its group there.
    slot: Vec<(u32, u32)>,
    /// Each group's block, in order of first use.
    blocks: Vec<Block>,
    /// (group, user), sorted stably by group.
    members: Vec<(u32, Inst)>,
}

/// Keep an adjacent comparison and branch together when supplying a constant
/// edge argument. Operand-free materialization can precede either instruction;
/// inserting it between them forces selection to materialize the boolean.
fn rematerialization_point(func: &Function, user: Inst, preserve_branches: bool) -> InsertPoint {
    if preserve_branches {
        before_branch(func, user)
    } else {
        InsertPoint::Before(user)
    }
}

/// Before `user`, or before the comparison a branch `user` decides on when
/// the two are adjacent.
pub(crate) fn before_branch(func: &Function, user: Inst) -> InsertPoint {
    if let InstData::Brif { cond, .. } = *func.inst_data(user)
        && let ValueDef::Result(compare, _) = func.value_def(func.resolve(cond))
        && matches!(
            func.inst_data(compare),
            InstData::Icmp { .. } | InstData::Fcmp { .. }
        )
    {
        let insts = func.block_insts(func.inst_block(user));
        if insts.len() >= 2 && insts[insts.len() - 2] == compare {
            return InsertPoint::Before(compare);
        }
    }
    InsertPoint::Before(user)
}

fn rematerialize(
    func: &mut Function,
    inst: Inst,
    users: &[Inst],
    groups: &mut Groups,
    preserve_branches: bool,
) -> bool {
    let result = func.first_result(inst);
    let home = func.inst_block(inst);
    let first_block = func.inst_block(users[0]);
    // A single user block needs no grouping or copies. This is the common
    // case; preserve its existing position when that block is already home.
    if users
        .iter()
        .all(|&user| func.inst_block(user) == first_block)
    {
        if first_block == home {
            return false;
        }
        let first =
            first_user(func, first_block, users.iter().copied()).expect("a user in its block");
        func.move_inst(
            inst,
            rematerialization_point(func, first, preserve_branches),
        );
        return true;
    }
    // Group the users by block, blocks in order of first use and users in
    // their given order within each.
    let Groups {
        slot,
        blocks,
        members,
    } = groups;
    let producer = inst.index() as u32;
    blocks.clear();
    members.clear();
    for &user in users {
        let b = func.inst_block(user);
        let slot = &mut slot[b.index()];
        if slot.0 != producer {
            *slot = (producer, blocks.len() as u32);
            blocks.push(b);
        }
        members.push((slot.1, user));
    }
    members.sort_by_key(|&(group, _)| group);
    // The group that keeps `inst` itself rather than a copy.
    let kept = match blocks.iter().position(|&b| b == home) {
        // Keep its place in its own block.
        Some(i) => i,
        None => {
            let user =
                first_user(func, blocks[0], users.iter().copied()).expect("a user in its block");
            func.move_inst(inst, rematerialization_point(func, user, preserve_branches));
            0
        }
    };
    let changed = blocks.len() > 1 || func.inst_block(inst) != home;
    let data = func.inst_data(inst).clone();
    let mut start = 0;
    for (group, &block) in blocks.iter().enumerate() {
        let end = start + members[start..].partition_point(|&(g, _)| g as usize == group);
        let local = &members[start..end];
        start = end;
        if group == kept {
            continue;
        }
        let first = first_user(func, block, local.iter().map(|&(_, user)| user))
            .expect("a user in its block");
        let copy = func.insert_inst(
            rematerialization_point(func, first, preserve_branches),
            data.clone(),
        );
        func.set_inst_loc(copy, func.inst_loc(inst));
        let copy = func.first_result(copy);
        for &(_, user) in local {
            func.replace_inst_operand(user, result, copy);
        }
    }
    changed
}

/// The first instruction in `block`, in layout order, among `users`. Asks
/// for the positions of the few users there rather than scanning the block,
/// which grows as instructions are hoisted into it.
fn first_user(
    func: &Function,
    block: Block,
    users: impl IntoIterator<Item = Inst>,
) -> Option<Inst> {
    users
        .into_iter()
        .filter(|&user| func.inst_block(user) == block)
        .min_by_key(|&user| func.inst_index(user))
}

#[cfg(test)]
mod legacy_x87_tests {
    use super::*;

    #[test]
    fn owned_images_pin_f80_results_operands_and_constants_only() {
        let src = r#"
func @f(ptr,ptr,ptr,i64) {
block0(v0:ptr,v1:ptr,v2:ptr,v3:i64):
 v4 = load.f80 align 1 v1
 v5 = fconst.f80 0x3fff, 0x8000000000000000
 v6 = fadd v4,v5
 v7 = fneg v6
 v8 = fcmp.eq v4,v5
 v9 = fptosi.i64 v4
 v10 = iconst.i64 7
 v11 = iadd v3,v10
 intrinsic x86_x87_frstor32(v0)
 jump block1
block1:
 store align 1 v5,v2
 store align 1 v6,v2
 store align 1 v7,v2
 store align 1 v8,v2
 store align 1 v9,v2
 store align 1 v11,v2
 intrinsic x86_x87_fnsave32(v0)
 return
}
"#;
        let mut m = keel_ir::parse(src).unwrap();
        keel_ir::verify_module(&m).unwrap();
        let f = &mut m.functions[0];
        let entry = f.entry_block().unwrap();
        let mut protected = Vec::new();
        let mut integer = None;
        for (_, i) in f.layout_insts() {
            match f.inst_data(i) {
                InstData::F80const { .. }
                | InstData::Unary { .. }
                | InstData::Fcmp { .. }
                | InstData::Convert { .. }
                | InstData::Binary {
                    op: BinaryOp::Fadd, ..
                } => protected.push(i),
                InstData::Binary {
                    op: BinaryOp::Iadd, ..
                } => integer = Some(i),
                _ => {}
            }
        }
        assert_eq!(protected.len(), 5);
        assert!(run(f));
        for i in protected {
            assert_eq!(
                f.inst_block(i),
                entry,
                "F80 operation moved: {:?}",
                f.inst_data(i)
            );
        }
        assert_ne!(
            f.inst_block(integer.unwrap()),
            entry,
            "integer GCM disabled"
        );
        keel_ir::verify_module(&m).unwrap();
    }
}
