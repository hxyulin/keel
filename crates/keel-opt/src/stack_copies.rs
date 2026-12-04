//! Give integer copies of private stack objects the floating-point types of
//! the fields they move.
//!
//! C struct assignment and small memory copies move the bytes of an object as
//! `i64` and `i32` words. `stack-forward` and `stack-promote` need a load to
//! have the type of the store that feeds it, so one such copy would keep a
//! field of type `f32` or `f64` in memory. A load that only supplies stores
//! carries no integer meaning: it can be a load of the field's type, or one
//! load for each `f32` in the word.
//!
//! Copies connect the halves of words in different slots. A half changes type
//! only if every other access to the halves it is connected to agrees. A copy
//! to or from a struct that calls pass in two integer registers stays integer.
use crate::ir_match::{def, int_const};
use crate::stack_address::{Addresses, max_width};
use keel_ir::fxhash::{FxHashMap, FxHashSet};
use keel_ir::{
    BinaryOp, Block, Function, InsertPoint, Inst, InstData, MemoryFlags, Purpose, Signature,
    StackSlot, Type, Value,
};

/// A byte of a slot.
type Place = (StackSlot, usize);

const HALF: usize = 4;

/// What the accesses other than copies see in four bytes.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Unused,
    F32,
    F64Low,
    F64High,
    Other,
}

impl Kind {
    fn join(self, other: Self) -> Self {
        match (self, other) {
            (Self::Unused, kind) | (kind, Self::Unused) => kind,
            (a, b) if a == b => a,
            _ => Self::Other,
        }
    }
}

/// The source of a copied word.
#[derive(Clone, Copy)]
enum Word {
    /// A load whose result is only stored.
    Load(Inst),
    Const(u64),
}

struct Copy {
    word: Word,
    ty: Type,
    stores: Vec<Inst>,
}

/// Connected halves of words, as a union-find forest.
#[derive(Default)]
struct Halves {
    index: FxHashMap<Place, usize>,
    parent: Vec<usize>,
    kind: Vec<Kind>,
}

impl Halves {
    fn kind(&mut self, node: usize) -> &mut Kind {
        let root = self.root(node);
        &mut self.kind[root]
    }

    fn root(&mut self, mut node: usize) -> usize {
        while self.parent[node] != node {
            self.parent[node] = self.parent[self.parent[node]];
            node = self.parent[node];
        }
        node
    }

    fn node(&mut self, accesses: &Accesses, place: Place) -> usize {
        let next = self.parent.len();
        let node = *self.index.entry(place).or_insert(next);
        if node == next {
            self.parent.push(next);
            self.kind.push(accesses.kind(place));
        }
        node
    }

    fn join(&mut self, a: usize, b: usize) {
        let (a, b) = (self.root(a), self.root(b));
        if a != b {
            self.parent[b] = a;
            self.kind[a] = self.kind[a].join(self.kind[b]);
        }
    }
}

/// The type of the access to each byte, and the byte's offset in it. `None`
/// marks a byte with integer, pointer, vector or disagreeing accesses.
#[derive(Default)]
struct Accesses(FxHashMap<Place, Option<(Type, usize)>>);

impl Accesses {
    fn add(&mut self, (slot, offset): Place, ty: Type) {
        for n in 0..max_width(ty) {
            let float = matches!(ty, Type::F32 | Type::F64).then_some((ty, n));
            let byte = self.0.entry((slot, offset + n)).or_insert(float);
            if *byte != float {
                *byte = None;
            }
        }
    }

    fn kind(&self, (slot, offset): Place) -> Kind {
        (0..HALF).fold(Kind::Unused, |kind, n| {
            kind.join(match self.0.get(&(slot, offset + n)) {
                None => Kind::Unused,
                Some(&Some((Type::F32, at))) if at == n => Kind::F32,
                Some(&Some((Type::F64, at))) if at == n => Kind::F64Low,
                Some(&Some((Type::F64, at))) if at == n + HALF => Kind::F64High,
                Some(_) => Kind::Other,
            })
        })
    }
}

/// Retype the copies of floating-point fields in slots that do not escape.
/// The addresses of new accesses are added to `addresses`.
pub(crate) fn run(
    f: &mut Function,
    addresses: &mut Addresses,
    escaped: &FxHashSet<StackSlot>,
) -> bool {
    let (copies, accesses) = collect(f, addresses, escaped);
    let pairs = IntegerPairs::new(f, addresses);
    let mut halves = Halves::default();
    // Each copy's first private place in each half, which stands for all.
    let mut work = Vec::new();
    for copy in copies {
        let load = match copy.word {
            Word::Load(inst) => Some(inst),
            Word::Const(_) => None,
        };
        let mut nodes = [None; 2];
        let mut integer = false;
        for &inst in copy.stores.iter().chain(&load) {
            integer |= pairs.contains(f, addresses, inst);
            if let Some((slot, offset)) = private(f, addresses, escaped, inst) {
                let halves_used = max_width(copy.ty) / HALF;
                for (half, joined) in nodes.iter_mut().enumerate().take(halves_used) {
                    let node = halves.node(&accesses, (slot, offset + half * HALF));
                    halves.join(*joined.get_or_insert(node), node);
                }
            }
        }
        for node in nodes.into_iter().flatten().filter(|_| integer) {
            *halves.kind(node) = Kind::Other;
        }
        work.push((copy, nodes));
    }
    let mut edits = Edits::default();
    for (copy, nodes) in work {
        let kinds = nodes.map(|n| n.map_or(Kind::Unused, |n| *halves.kind(n)));
        let part = |n: usize| {
            let ty = if kinds[n] == Kind::F32 {
                Type::F32
            } else {
                Type::I32
            };
            (n * HALF, ty)
        };
        let parts = match kinds {
            [Kind::F64Low, Kind::F64High] => vec![(0, Type::F64)],
            [Kind::F32, _] if copy.ty == Type::I32 => vec![part(0)],
            [Kind::F32, _] | [_, Kind::F32] if can_split(f, &copy) => vec![part(0), part(1)],
            _ => continue,
        };
        rewrite(f, addresses, &copy, &parts, &mut edits);
    }
    edits.apply(f)
}

/// Instructions to replace by new ones. A block can have many, so it is put
/// together once.
#[derive(Default)]
struct Edits {
    replaced: FxHashMap<Inst, Vec<Inst>>,
    /// The old length of each block that has its new instructions at the end.
    lengths: FxHashMap<Block, usize>,
}

impl Edits {
    /// Replaces `inst` by what `build` inserts at the point it is given.
    fn replace<T>(
        &mut self,
        f: &mut Function,
        inst: Inst,
        build: impl FnOnce(&mut Function, InsertPoint) -> T,
    ) -> T {
        let block = f.inst_block(inst);
        let start = f.block_insts(block).len();
        self.lengths.entry(block).or_insert(start);
        let built = build(f, InsertPoint::End(block));
        let new = &f.block_insts(block)[start..];
        self.replaced.entry(inst).or_default().extend(new);
        built
    }

    fn apply(self, f: &mut Function) -> bool {
        for (&block, &length) in &self.lengths {
            let insts = f.block_insts(block)[..length].to_vec();
            let facts: Vec<_> = (insts.iter())
                .filter_map(|&i| Some((i, *f.inst_facts(i)?)))
                .filter(|(i, _)| !self.replaced.contains_key(i))
                .collect();
            f.detach_insts(block, 0);
            for inst in &insts {
                let new = self.replaced.get(inst);
                f.attach_insts(block, new.map_or(std::slice::from_ref(inst), |new| new));
            }
            for (inst, facts) in facts {
                f.set_inst_facts(inst, facts)
                    .expect("the instruction did not change");
            }
        }
        !self.lengths.is_empty()
    }
}

/// The place an instruction accesses, in a slot that does not escape.
fn private(
    f: &Function,
    addresses: &Addresses,
    escaped: &FxHashSet<StackSlot>,
    access: Inst,
) -> Option<Place> {
    let (InstData::Load { addr, .. } | InstData::Store { addr, .. }) = *f.inst_data(access) else {
        return None;
    };
    let at = *addresses.get(&f.resolve(addr))?;
    (!escaped.contains(&at.0)).then_some(at)
}

/// The memory that calls and returns exchange with two integer registers.
struct IntegerPairs {
    params: FxHashSet<Value>,
    slots: FxHashSet<StackSlot>,
}

impl IntegerPairs {
    fn new(f: &Function, addresses: &Addresses) -> Self {
        let passed = |sig: &Signature, args: &[Value]| -> Vec<Value> {
            let pair = |purpose: &Purpose| matches!(purpose, Purpose::ByVal(l) | Purpose::Sret(l) if crate::private_aggregate::pair(l));
            (sig.params.iter().zip(args))
                .filter(|(param, _)| pair(&param.purpose))
                .map(|(_, &value)| f.resolve(value))
                .collect()
        };
        let entry = f.entry_block().map_or(&[][..], |b| f.block_params(b));
        let params = passed(&f.sig, entry).into_iter().collect();
        let mut slots = FxHashSet::default();
        for (_, inst) in f.layout_insts() {
            if let Some(args) = f.inst_data(inst).call_args()
                && let Some(sig) = f.call_signature(inst)
            {
                let passed = passed(sig, args);
                slots.extend(passed.iter().filter_map(|v| Some(addresses.get(v)?.0)));
            }
        }
        Self { params, slots }
    }

    fn contains(&self, f: &Function, addresses: &Addresses, access: Inst) -> bool {
        let (InstData::Load { addr, .. } | InstData::Store { addr, .. }) = *f.inst_data(access)
        else {
            return false;
        };
        let addr = f.resolve(addr);
        if let Some((slot, _)) = addresses.get(&addr) {
            return self.slots.contains(slot);
        }
        let base = match def(f, addr).map(|inst| f.inst_data(inst)) {
            Some(&InstData::Binary {
                op: BinaryOp::Ptradd,
                args,
            }) => f.resolve(args[0]),
            _ => addr,
        };
        self.params.contains(&base)
    }
}

/// List the copied words and the other accesses to private slots.
fn collect(
    f: &Function,
    addresses: &Addresses,
    escaped: &FxHashSet<StackSlot>,
) -> (Vec<Copy>, Accesses) {
    let word = |ty| matches!(ty, Type::I32 | Type::I64);
    // The copy that each loaded word may start, until another use turns up.
    let mut loads = FxHashMap::default();
    let mut copies = Vec::new();
    for (_, inst) in f.layout_insts() {
        if let InstData::Load { ty, flags, .. } = *f.inst_data(inst)
            && word(ty)
            && !flags.volatile
        {
            let value = f.first_result(inst);
            if f.resolve(value) == value {
                loads.insert(value, copies.len());
                copies.push(Copy {
                    word: Word::Load(inst),
                    ty,
                    stores: Vec::new(),
                });
            }
        }
    }
    let mut constants = Vec::new();
    for (_, inst) in f.layout_insts() {
        let data = f.inst_data(inst);
        let stored = match *data {
            InstData::Store { value, flags, .. } if !flags.volatile => Some(f.resolve(value)),
            _ => None,
        };
        data.for_each_operand(|v| {
            let v = f.resolve(v);
            if stored != Some(v) {
                loads.remove(&v);
            } else if let Some(&copy) = loads.get(&v) {
                copies[copy].stores.push(inst);
            }
        });
        if let Some(value) = stored
            && word(f.value_type(value))
            && let Some(bits) = int_const(f, value)
            && private(f, addresses, escaped, inst).is_some()
        {
            constants.push(Copy {
                word: Word::Const(bits as u64),
                ty: f.value_type(value),
                stores: vec![inst],
            });
        }
    }
    let mut accesses = Accesses::default();
    for (_, inst) in f.layout_insts() {
        let (ty, copied) = match *f.inst_data(inst) {
            InstData::Load { ty, .. } => (ty, loads.contains_key(&f.first_result(inst))),
            InstData::Store { value, .. } => {
                let value = f.resolve(value);
                let copied = loads.contains_key(&value) || int_const(f, value).is_some();
                (f.value_type(value), copied)
            }
            _ => continue,
        };
        if !(word(ty) && copied)
            && let Some(place) = private(f, addresses, escaped, inst)
        {
            accesses.add(place, ty);
        }
    }
    copies.retain(|copy| {
        matches!(copy.word, Word::Load(inst) if loads.contains_key(&f.first_result(inst)))
            && !copy.stores.is_empty()
    });
    copies.append(&mut constants);
    (copies, accesses)
}

/// Two stores may replace one when a fault between them is not observable.
fn can_split(f: &Function, copy: &Copy) -> bool {
    !f.attrs.preserve_memory_faults
        && copy.stores.iter().all(|&store| {
            matches!(f.inst_data(store), InstData::Store { flags, .. } if flags.trap_ub || flags.notrap)
        })
}

fn rewrite(
    f: &mut Function,
    addresses: &mut Addresses,
    copy: &Copy,
    parts: &[(usize, Type)],
    edits: &mut Edits,
) {
    let values: Vec<_> = match copy.word {
        Word::Load(inst) => {
            let InstData::Load { addr, flags, .. } = *f.inst_data(inst) else {
                unreachable!("a copy starts at a load")
            };
            let loc = f.inst_loc(inst);
            edits.replace(f, inst, |f, at| {
                let load = |&(delta, ty)| {
                    let (addr, flags) = part(f, addresses, at, addr, flags, delta);
                    f.ins(at).loc(loc).load_with_flags(ty, addr, flags)
                };
                parts.iter().map(load).collect()
            })
        }
        Word::Const(bits) => edits.replace(f, copy.stores[0], |f, at| {
            let constant = |&(delta, ty): &(usize, Type)| {
                let bits = bits >> (delta * 8);
                let data = match ty {
                    Type::F64 => InstData::Fconst { ty, bits },
                    Type::F32 => InstData::Fconst {
                        ty,
                        bits: bits & u64::from(u32::MAX),
                    },
                    _ => InstData::iconst(ty, bits as i64),
                };
                let inst = f.insert_inst(at, data);
                f.first_result(inst)
            };
            parts.iter().map(constant).collect()
        }),
    };
    for &store in &copy.stores {
        let InstData::Store { addr, flags, .. } = *f.inst_data(store) else {
            unreachable!("a copy ends at stores")
        };
        let loc = f.inst_loc(store);
        edits.replace(f, store, |f, at| {
            for (&(delta, _), &value) in parts.iter().zip(&values) {
                let (addr, flags) = part(f, addresses, at, addr, flags, delta);
                f.ins(at).loc(loc).store_with_flags(value, addr, flags);
            }
        });
    }
}

/// The address and flags for the part of an access that starts `delta` bytes in.
fn part(
    f: &mut Function,
    addresses: &mut Addresses,
    at: InsertPoint,
    addr: Value,
    flags: MemoryFlags,
    delta: usize,
) -> (Value, MemoryFlags) {
    if delta == 0 {
        return (addr, flags);
    }
    let offset = f.ins(at).iconst(Type::I64, delta as i64);
    let part = f.ins(at).ptradd(addr, offset);
    if let Some(&(slot, base)) = addresses.get(&f.resolve(addr)) {
        addresses.insert(part, (slot, base + delta));
    }
    let align = flags.align.min(delta as u32);
    (part, MemoryFlags { align, ..flags })
}
