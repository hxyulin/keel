//! Combine the byte accesses that assemble or store one value into one access,
//! with a byte swap for the reverse order. Nothing but pure instructions and
//! movable accesses may stand between the combined ones, and the combined
//! access touches exactly their bytes. A covering store can also absorb a
//! narrow field update when the intervening read uses only the new bits.
use super::{LazyUsers, Rule, Uses};
use crate::ir_match::{binary_args, def, int_bits, int_const};
use keel_ir::fxhash::FxHashSet;
use keel_ir::{
    BinaryOp, Block, ConvertOp, Function, InsertPoint, Inst, InstData as D, MemoryEffects,
    MemoryFlags, Type, UnaryOp, Value,
};

// Bound recognition independently of function size.
const MAX_ADDRESS_DEPTH: usize = 8;
/// An eight-byte assembly has 30 instructions besides its addresses.
const MAX_CHAIN: usize = 40;
const MAX_WINDOW: usize = 128;

/// `base + index + offset`. Only literal offsets are peeled; other address
/// arithmetic stays an opaque root. Never infer adjacency from alignment or
/// pointer ordering.
#[derive(Clone, Copy, PartialEq)]
struct Address {
    root: (Value, Option<Value>),
    offset: i64,
}

fn address(f: &Function, value: Value) -> Option<Address> {
    let mut root = (f.resolve(value), None);
    let mut offset = 0i64;
    for _ in 0..MAX_ADDRESS_DEPTH {
        let Some((_, [base, step])) = binary_args(f, root.0, BinaryOp::Ptradd) else {
            return Some(Address { root, offset });
        };
        if let Some(n) = int_const(f, step) {
            offset = offset.checked_add(n)?;
        } else if root.1.is_none() {
            let grouped = binary_args(f, step, BinaryOp::Iadd)
                .and_then(|(_, [x, n])| Some((x, int_const(f, n)?)));
            let (index, n) = grouped.unwrap_or((step, 0));
            offset = offset.checked_add(n)?;
            root.1 = Some(index);
        } else {
            return Some(Address { root, offset });
        }
        root.0 = base;
    }
    None
}

/// Whether other accesses that the program executes anyway may cross this one.
fn movable(flags: &MemoryFlags) -> bool {
    !flags.volatile && (flags.trap_ub || flags.notrap)
}

/// Whether an access cannot move across this instruction, which is not a store.
fn is_barrier(data: &D) -> bool {
    data.memory_effects() != MemoryEffects::None || data.may_trap()
}

/// The flags of an access made of several, the first of them the lowest.
fn combined(flags: &[MemoryFlags]) -> Option<MemoryFlags> {
    let notrap = flags.iter().all(|f| f.notrap);
    let trap_ub = flags.iter().all(|f| f.trap_ub);
    (notrap || trap_ub).then_some(MemoryFlags {
        notrap,
        trap_ub,
        ..flags[0]
    })
}

fn int_type(bytes: usize) -> Type {
    match bytes {
        2 => Type::I16,
        4 => Type::I32,
        _ => Type::I64,
    }
}

fn width(f: &Function, value: Value) -> Option<usize> {
    match f.value_type(value) {
        Type::I8 => Some(1),
        Type::I16 => Some(2),
        Type::I32 => Some(4),
        Type::I64 => Some(8),
        _ => None,
    }
}

/// A byte shift by a literal, in bytes.
fn byte_shift(f: &Function, amount: Value, width: usize) -> Option<usize> {
    let bits = int_const(f, amount)?;
    (bits % 8 == 0 && (0..8 * width as i64).contains(&bits)).then_some(bits as usize / 8)
}

/// A byte of a value: which loaded byte it is, or `None` for zero.
type Bytes = [Option<Address>; 8];

#[derive(Default)]
struct Assembly {
    chain: Vec<Inst>,
    loads: Vec<Inst>,
}

impl Assembly {
    fn bytes(&mut self, f: &Function, block: Block, value: Value) -> Option<Bytes> {
        let inst = def(f, value)?;
        if self.chain.len() == MAX_CHAIN
            || f.inst_block(inst) != block
            || f.inst_loc(inst).is_some()
        {
            return None;
        }
        self.chain.push(inst);
        let width = width(f, value)?;
        let mut bytes = Bytes::default();
        match *f.inst_data(inst) {
            D::Load { addr, flags, .. } if movable(&flags) => {
                let first = address(f, addr)?;
                for (i, byte) in bytes[..width].iter_mut().enumerate() {
                    *byte = Some(Address {
                        offset: first.offset.checked_add(i as i64)?,
                        ..first
                    });
                }
                self.loads.push(inst);
            }
            D::Convert {
                op: ConvertOp::Uext,
                arg,
                ..
            } => bytes = self.bytes(f, block, f.resolve(arg))?,
            D::Unary {
                op: UnaryOp::Bswap,
                arg,
            } => {
                bytes = self.bytes(f, block, f.resolve(arg))?;
                bytes[..width].reverse();
            }
            D::Binary {
                op: BinaryOp::Shl,
                args,
            } => {
                let shift = byte_shift(f, args[1], width)?;
                let arg = self.bytes(f, block, f.resolve(args[0]))?;
                bytes[shift..width].copy_from_slice(&arg[..width - shift]);
            }
            D::Binary {
                op: BinaryOp::Or | BinaryOp::Iadd | BinaryOp::Xor,
                args,
            } => {
                // The second operand is the shorter one in the usual spelling.
                bytes = self.bytes(f, block, f.resolve(args[1]))?;
                for (byte, other) in
                    bytes
                        .iter_mut()
                        .zip(self.bytes(f, block, f.resolve(args[0]))?)
                {
                    if byte.is_some() && other.is_some() {
                        return None;
                    }
                    *byte = byte.or(other);
                }
            }
            _ => return None,
        }
        Some(bytes)
    }
}

/// The lowest address and the size of a run of consecutive bytes, and whether
/// they are reversed.
fn run_of(bytes: &[Option<Address>]) -> Option<(Address, usize, bool)> {
    let size = bytes.iter().take_while(|b| b.is_some()).count();
    if !matches!(size, 2 | 4 | 8) || bytes[size..].iter().any(|b| b.is_some()) {
        return None;
    }
    let first = bytes[0]?;
    let follows = |sign: i64| {
        bytes[..size].iter().flatten().enumerate().all(|(i, b)| {
            b.root == first.root && Some(b.offset) == first.offset.checked_add(sign * i as i64)
        })
    };
    if follows(1) {
        Some((first, size, false))
    } else {
        follows(-1).then_some((bytes[size - 1]?, size, true))
    }
}

/// Adds the instructions it replaces to `dead`.
fn combine_loads(
    f: &mut Function,
    uses: &LazyUsers,
    assembly: &mut Assembly,
    root: Inst,
    dead: &mut FxHashSet<Inst>,
) -> bool {
    assembly.chain.clear();
    assembly.loads.clear();
    let value = f.first_result(root);
    let block = f.inst_block(root);
    let bytes = assembly.bytes(f, block, value);
    let Some((lowest, size, reversed)) = bytes.and_then(|bytes| run_of(&bytes)) else {
        return false;
    };
    let Assembly { chain, loads } = assembly;
    if loads.len() < 2
        || chain[1..]
            .iter()
            .any(|&i| !Uses::Users(uses).single(f, f.first_result(i)))
    {
        return false;
    }
    let end = f.inst_index(root);
    let window = &f.block_insts(block)[end.saturating_sub(2 * MAX_WINDOW)..end];
    let position = |inst| window.iter().position(|&i| i == inst);
    let Some(order) = loads
        .iter()
        .map(|&i| position(i))
        .collect::<Option<Vec<_>>>()
    else {
        return false;
    };
    let (start, end) = (*order.iter().min().unwrap(), *order.iter().max().unwrap());
    if end - start > MAX_WINDOW
        || window[start..end].iter().any(|&i| match f.inst_data(i) {
            D::Load { flags, .. } => !movable(flags),
            data => is_barrier(data),
        })
    {
        return false;
    }
    let last = window[end];
    let access = |f: &Function, i: Inst| match *f.inst_data(i) {
        D::Load { addr, flags, .. } => (addr, flags),
        _ => unreachable!(),
    };
    loads.sort_by_key(|&i| address(f, access(f, i).0).map(|a| a.offset));
    // A shift can drop the first bytes of the lowest load.
    if address(f, access(f, loads[0]).0) != Some(lowest) {
        return false;
    }
    let flags: Vec<_> = loads.iter().map(|&i| access(f, i).1).collect();
    let Some(flags) = combined(&flags) else {
        return false;
    };
    let ty = f.value_type(value);
    let narrow = int_type(size);
    let at = InsertPoint::Before(last);
    let load = D::Load {
        ty: narrow,
        addr: access(f, loads[0]).0,
        flags,
    };
    let load = f.insert_inst(at, load);
    let mut whole = f.first_result(load);
    if reversed {
        whole = f.ins(at).unary(UnaryOp::Bswap, whole);
    }
    if narrow != ty {
        whole = f.ins(at).convert(ConvertOp::Uext, ty, whole);
    }
    f.replace_all_uses(value, whole);
    dead.extend(&*chain);
    Rule::ByteLoads.hit();
    true
}

/// One byte of `value`, counted from the low end, stored at `address`.
struct ByteStore {
    inst: Inst,
    address: Address,
    flags: MemoryFlags,
    value: Value,
    byte: usize,
}

fn byte_store(f: &Function, inst: Inst) -> Option<ByteStore> {
    let D::Store { value, addr, flags } = *f.inst_data(inst) else {
        return None;
    };
    if f.value_type(value) != Type::I8 || !movable(&flags) || f.inst_loc(inst).is_some() {
        return None;
    }
    let mut value = f.resolve(value);
    let mut byte = 0;
    // The byte stays within the value at every step, so the shifted-in and
    // extended bits never count.
    while let Some(inst) = def(f, value) {
        let next = match *f.inst_data(inst) {
            D::Convert {
                op: ConvertOp::Trunc,
                arg,
                ..
            } if width(f, f.resolve(arg)).is_some() => arg,
            D::Binary {
                op: BinaryOp::Ushr | BinaryOp::Sshr,
                args,
            } => {
                let width = width(f, value)?;
                match byte_shift(f, args[1], width) {
                    Some(shift) if byte + shift < width => byte += shift,
                    _ => break,
                }
                args[0]
            }
            _ => break,
        };
        value = f.resolve(next);
    }
    Some(ByteStore {
        inst,
        address: address(f, addr)?,
        flags,
        value,
        byte,
    })
}

/// Combines stores that only pure instructions separate, and adds those it
/// replaces to `dead`.
fn combine_stores(
    f: &mut Function,
    mut stores: Vec<ByteStore>,
    dead: &mut FxHashSet<Inst>,
) -> bool {
    let Some(at) = stores.last().map(|s| InsertPoint::Before(s.inst)) else {
        return false;
    };
    stores.sort_by_key(|s| s.address.offset);
    let same = |s: &[ByteStore]| s[0].address.offset == s[1].address.offset;
    if stores.windows(2).any(same) {
        return false;
    }
    let mut changed = false;
    let mut rest = &stores[..];
    while rest.len() > 1 {
        let found = [8, 4, 2].into_iter().find_map(|size| {
            let run = rest.get(..size)?;
            let low = run[0].byte.min(run[size - 1].byte);
            let reversed = run[0].byte != low;
            let follows = run.iter().enumerate().all(|(i, s)| {
                s.byte == low + if reversed { size - 1 - i } else { i }
                    && Some(s.address.offset) == run[0].address.offset.checked_add(i as i64)
            });
            let flags: Vec<_> = run.iter().map(|s| s.flags).collect();
            follows.then(|| Some((size, low, reversed, combined(&flags)?)))?
        });
        let Some((size, low, reversed, flags)) = found else {
            rest = &rest[1..];
            continue;
        };
        let (run, left) = rest.split_at(size);
        let D::Store { addr, .. } = *f.inst_data(run[0].inst) else {
            unreachable!()
        };
        let mut value = run[0].value;
        let ty = f.value_type(value);
        if low != 0 {
            let shift = f.ins(at).iconst(ty, 8 * low as i64);
            value = f.ins(at).binary(BinaryOp::Ushr, value, shift);
        }
        if ty != int_type(size) {
            value = f.ins(at).convert(ConvertOp::Trunc, int_type(size), value);
        }
        if reversed {
            value = f.ins(at).unary(UnaryOp::Bswap, value);
        }
        f.ins(at).store_with_flags(value, addr, flags);
        dead.extend(run.iter().map(|s| s.inst));
        changed = true;
        Rule::ByteStores.hit();
        rest = left;
    }
    changed
}

/// Adjacent bit-fields can use different storage widths. For
/// store(part), word = load(), store(... | (word & mask)), forward the
/// bits selected by the mask if the first store supplies all of them.
/// The last store must cover every byte written by the first. Both
/// read and write footprints stay intact, including for trap_ub.
fn combine_fields(f: &mut Function, uses: &LazyUsers, and: Inst) -> Option<Inst> {
    let D::Binary {
        args: [word, mask], ..
    } = *f.inst_data(and)
    else {
        return None;
    };
    let bits = int_bits(f, mask)?;
    let bytes = width(f, word)?;
    if bytes == 1 || f.inst_loc(and).is_some() {
        return None;
    }
    let load = def(f, word)?;
    let D::Load { ty, addr, flags } = *f.inst_data(load) else {
        return None;
    };
    if !movable(&flags) || f.inst_loc(load).is_some() {
        return None;
    }

    // Only pure instructions may separate the three accesses. In
    // particular, no other read may observe the intermediate write.
    let insts = f.block_insts(f.inst_block(and));
    let pos = f.inst_index(and);
    let pinned = |&i: &Inst| f.inst_data(i).is_pinned() || is_barrier(f.inst_data(i));
    let mut before = insts[pos.saturating_sub(MAX_WINDOW)..pos]
        .iter()
        .copied()
        .rev()
        .filter(pinned);
    if before.next()? != load {
        return None;
    }
    let first = before.next()?;
    let last = insts[pos + 1..]
        .iter()
        .copied()
        .take(MAX_WINDOW)
        .find(pinned)?;
    let D::Store {
        value: part,
        addr: dest,
        flags: narrow,
    } = *f.inst_data(first)
    else {
        return None;
    };
    let D::Store {
        value,
        addr: out,
        flags: wide,
    } = *f.inst_data(last)
    else {
        return None;
    };
    if !movable(&narrow)
        || !movable(&wide)
        || f.inst_loc(first).is_some()
        || f.inst_loc(last).is_some()
        || f.value_type(value) != ty
    {
        return None;
    }
    combined(&[narrow, flags, wide])?;
    let whole = address(f, addr)?;
    let small = address(f, dest)?;
    let offset = usize::try_from(small.offset.checked_sub(whole.offset)?).ok()?;
    let n = width(f, part)?;
    if whole != address(f, out)? || whole.root != small.root || n >= bytes || offset > bytes - n {
        return None;
    }
    // Keel's targets are little-endian. The mask must select only bits
    // inside the narrow write, even for a sign-extended literal.
    let shift = 8 * offset;
    let covered = super::mask(f.value_type(part)) << shift;
    if bits & !covered != 0 || !Uses::Users(uses).single(f, f.resolve(word)) {
        return None;
    }
    // Discard preserved bits of a packed field before widening it.
    let unused = |v| super::possible_bits(f, v) & (bits >> shift) == 0;
    let source = match binary_args(f, part, BinaryOp::Or) {
        Some((_, [x, y])) if unused(x) => y,
        Some((_, [x, y])) if unused(y) => x,
        _ => part,
    };
    if unused(source) {
        f.replace_inst(and, D::iconst(ty, 0));
    } else {
        let at = InsertPoint::Before(and);
        let mut field = f.ins(at).uext(ty, source);
        if shift != 0 {
            let amount = f.ins(at).iconst(ty, shift as i64);
            field = f.ins(at).binary(BinaryOp::Shl, field, amount);
        }
        f.replace_inst_operand(and, word, field);
    }
    Rule::ByteStores.hit();
    Some(first)
}

/// Takes the instructions out of their blocks, each block at once.
fn remove(f: &mut Function, dead: &FxHashSet<Inst>) {
    let blocks: FxHashSet<_> = dead.iter().map(|&i| f.inst_block(i)).collect();
    for block in blocks {
        let insts = f.block_insts(block).iter().copied();
        let removed: Vec<_> = insts.filter(|i| dead.contains(i)).collect();
        f.remove_insts(block, &removed);
    }
}

/// Whether `value` looks like one part of an assembly: shifted or extended.
fn is_part(f: &Function, value: Value) -> bool {
    match def(f, value).map(|inst| f.inst_data(inst)) {
        Some(D::Binary {
            op: BinaryOp::Shl,
            args,
        }) => int_const(f, args[1]).is_some_and(|bits| bits % 8 == 0),
        Some(D::Convert {
            op: ConvertOp::Uext,
            ..
        }) => true,
        _ => false,
    }
}

pub(super) fn run(f: &mut Function) -> bool {
    if !f.debug_vars.is_empty() {
        return false;
    }
    let mut assemblies = Vec::new();
    let mut groups = Vec::new();
    let mut fields = Vec::new();
    // Stores that belong together, with no barrier since the first.
    let mut group: Vec<ByteStore> = Vec::new();
    for (_, inst) in f.layout_insts() {
        let store = match f.inst_data(inst) {
            D::Binary {
                op: BinaryOp::Or | BinaryOp::Iadd | BinaryOp::Xor,
                args,
            } => {
                if args.iter().any(|&v| is_part(f, v)) {
                    assemblies.push(inst);
                }
                continue;
            }
            D::Binary {
                op: BinaryOp::And,
                args: [word, _],
            } => {
                if !f.attrs.preserve_memory_faults
                    && matches!(def(f, *word).map(|i| f.inst_data(i)), Some(D::Load { .. }))
                {
                    fields.push(inst);
                }
                continue;
            }
            D::Store { .. } => byte_store(f, inst),
            data if group.is_empty() || !(is_barrier(data) || data.is_terminator()) => continue,
            _ => None,
        };
        let joins = |store: &ByteStore| {
            group.first().is_some_and(|first| {
                first.value == store.value && first.address.root == store.address.root
            })
        };
        if !store.as_ref().is_some_and(joins) {
            if group.len() > 1 {
                groups.push(std::mem::take(&mut group));
            }
            group.clear();
        }
        group.extend(store);
    }
    let mut changed = false;
    // Build use counts only after finding a candidate. Outer assemblies come
    // last in a block and contain the inner ones.
    let uses = LazyUsers::new(f);
    let mut assembly = Assembly::default();
    let mut dead = FxHashSet::default();
    for root in assemblies.into_iter().rev() {
        changed |= !dead.contains(&root) && combine_loads(f, &uses, &mut assembly, root, &mut dead);
    }
    for group in groups {
        changed |= combine_stores(f, group, &mut dead);
    }
    if changed {
        remove(f, &dead);
    }
    if !fields.is_empty() {
        // The byte assemblies above may have changed the use counts.
        let uses = LazyUsers::new(f);
        let mut stores = FxHashSet::default();
        for and in fields.into_iter().rev() {
            if !dead.contains(&and)
                && let Some(first) = combine_fields(f, &uses, and)
            {
                stores.insert(first);
            }
        }
        if !stores.is_empty() {
            remove(f, &stores);
            changed = true;
        }
    }
    changed
}
