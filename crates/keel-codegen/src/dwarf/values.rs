//! Variable locations are observations of the selected machine operands.
//! They never add a use, extend an interval, or reserve a register.
use super::*;
use crate::regalloc::{Allocation, Loc};
use crate::select::Selection;
use keel_ir::{Block, DebugBinding, ValueDef};

#[derive(Default)]
pub(crate) struct Locations {
    // Inlining and copy propagation can give several names to one value.
    by_variable: Vec<Option<usize>>,
    lists: Vec<ValueList>,
}

struct ValueList {
    expression: Vec<u8>,
    ranges: Vec<(Inst, Inst)>,
}

impl SourceLocations {
    /// For a fixed allocation, a use proves the value is live in that
    /// block from its definition (or entry) up to the use. Stop *before*
    /// the last consuming sequence: it may overwrite its input before
    /// its final machine instruction. Never bridge a gap between blocks.
    #[expect(clippy::too_many_arguments, reason = "shared by both emitters")]
    pub(crate) fn plan_values(
        &mut self,
        func: &Function,
        alloc: &Allocation,
        order: &[Block],
        selection: &Selection,
        register: impl Fn(u8) -> u8,
        float_base: u8,
        spill: impl Fn(u32) -> Option<i64>,
    ) -> Option<Box<Locations>> {
        if func.debug_values.is_empty() || func.attrs.naked {
            return None;
        }
        let mut split = FxHashSet::default();
        alloc.edits.for_each_binding(|part, _| {
            split.insert(part.value);
        });
        let mut lists = Vec::new();
        let mut bindings = FxHashMap::default();
        let mut track = |value, lists: &mut Vec<ValueList>| {
            if split.contains(&value) || func.value_type(value).bytes().is_some_and(|n| n > 8) {
                return None;
            }
            if let Some(&index) = bindings.get(&value) {
                return Some(index);
            }
            let mut expr = Vec::new();
            match alloc.loc(value)? {
                Loc::Reg(r) => expr.push(0x50 + register(r)), // DW_OP_regN
                Loc::FReg(r) => expr.extend_from_slice(&[0x90, float_base + r]), // DW_OP_regx
                Loc::Stack(slot) => {
                    expr.push(0x91); // DW_OP_fbreg
                    keel_util::leb128::signed(&mut expr, spill(slot)?.into());
                }
                Loc::Remat(_) => return None,
            }
            let index = lists.len();
            lists.push(ValueList {
                expression: expr,
                ranges: Vec::new(),
            });
            bindings.insert(value, index);
            Some(index)
        };
        let mut pairs = Vec::new();
        let mut by_variable: Vec<_> = func
            .debug_values
            .iter()
            .enumerate()
            .map(|(id, var)| match var.live_value(func)? {
                DebugBinding::Scalar(v) => track(v, &mut lists),
                DebugBinding::Pair(pair) => {
                    pairs.push((id, pair));
                    None
                }
            })
            .collect();
        // A piece may also have a scalar name. Build its ranges just once,
        // keeping unnamed pieces only until the intersections are known.
        let scalar_count = lists.len();
        for &(_, pair) in &pairs {
            for v in pair {
                track(v, &mut lists);
            }
        }
        if bindings.is_empty() {
            return None;
        }
        let mut seen = FxHashSet::default();
        let mut transfers = FxHashMap::<Loc, Vec<usize>>::default();
        for &block in order {
            seen.clear();
            let insts = func.block_insts(block);
            // A call can save a register in its own temporary spill slot,
            // then restore it, without any operand binding in the edits.
            // Neither home is valid for that entire lowering sequence.
            transfers.clear();
            if !alloc.edits.is_empty() {
                for (pos, &inst) in insts.iter().enumerate() {
                    if let Some(index) = alloc.edits.instruction_index(inst) {
                        let edit = alloc.edits.instruction(index);
                        for &(dst, src) in edit.before.iter().chain(&edit.after) {
                            for loc in [dst, src] {
                                let positions = transfers.entry(loc).or_default();
                                if positions.last() != Some(&pos) {
                                    positions.push(pos);
                                }
                            }
                        }
                    }
                }
            }
            for (end, &inst) in insts.iter().enumerate().rev() {
                selection.for_each_operand(func, inst, |v| {
                    let Some(&i) = bindings.get(&v) else { return };
                    if !seen.insert(v) {
                        return;
                    }
                    let mut start = match func.value_def(v) {
                        ValueDef::Result(def, _) if func.inst_block(def) == block => {
                            func.inst_index(def) + 1
                        }
                        _ => 0,
                    };
                    if start >= end {
                        return;
                    }
                    let mut range = |lo: usize, hi: usize| {
                        if lo < hi {
                            lists[i].ranges.push((insts[lo], insts[hi]));
                        }
                    };
                    if !transfers.is_empty()
                        && let Some(changes) = transfers.get(&alloc.loc(v).unwrap())
                    {
                        let first = changes.partition_point(|&p| p < start);
                        for &p in &changes[first..] {
                            if p >= end {
                                break;
                            }
                            range(start, p);
                            start = p + 1;
                        }
                    }
                    range(start, end);
                });
            }
        }
        if !pairs.is_empty() {
            let mut rank = vec![0; func.num_blocks()];
            for (i, block) in order.iter().enumerate() {
                rank[block.index()] = i;
            }
            let key = |i: Inst| (rank[func.inst_block(i).index()], func.inst_index(i));
            let mut composites = Vec::new();
            for (id, pair) in pairs {
                let [Some(&a), Some(&b)] = pair.map(|v| bindings.get(&v)) else {
                    continue;
                };
                let ranges = intersect(&lists[a].ranges, &lists[b].ranges, key);
                if ranges.is_empty() {
                    continue;
                }
                let mut expression = Vec::new();
                for (v, i) in pair.into_iter().zip([a, b]) {
                    expression.extend_from_slice(&lists[i].expression);
                    // Both native DWARF targets have eight-byte pointers.
                    let bytes = func.value_type(v).bytes().unwrap_or(8);
                    expression.extend_from_slice(&[0x93, bytes as u8]); // DW_OP_piece
                }
                by_variable[id] = Some(scalar_count + composites.len());
                composites.push(ValueList { expression, ranges });
            }
            lists.truncate(scalar_count);
            lists.extend(composites);
        }
        self.value_marks.resize(func.num_insts(), false);
        for list in &lists {
            for &(lo, hi) in &list.ranges {
                self.value_marks[lo.index()] = true;
                self.value_marks[hi.index()] = true;
            }
        }
        Some(Box::new(Locations { by_variable, lists }))
    }

    pub(crate) fn instruction(
        &mut self,
        out: &mut impl Sink,
        f: &Function,
        prefix: &str,
        inst: Inst,
    ) {
        if self.value_marks.get(inst.index()) == Some(&true) {
            out.label(numbered_label(prefix, &f.name, "_dv", inst.index()));
        }
        self.emit(out, &f.name, prefix, f.inst_loc(inst));
    }
}

// Both streams follow emitted block order. A transfer or last use of
// either piece ends the composite, even if its sibling stays live.
fn intersect(
    mut left: &[(Inst, Inst)],
    mut right: &[(Inst, Inst)],
    key: impl Fn(Inst) -> (usize, usize),
) -> Vec<(Inst, Inst)> {
    let mut ranges = Vec::new();
    while let (Some(&(a, b)), Some(&(c, d))) = (left.first(), right.first()) {
        let lo = if key(a) > key(c) { a } else { c };
        let hi = if key(b) < key(d) { b } else { d };
        if key(lo) < key(hi) {
            ranges.push((lo, hi));
        }
        if b == hi {
            left = &left[1..];
        }
        if d == hi {
            right = &right[1..];
        }
    }
    ranges
}

pub(super) fn emit_lists<T: Sink>(
    out: &mut T,
    format: Format,
    module: &Module,
    frames: &[FrameDebug],
    flush: &mut impl FnMut(&mut T),
) {
    let prefix = format.local();
    let mut first = true;
    for (index, (f, frame)) in module.functions.iter().zip(frames).enumerate() {
        if !first && index.is_multiple_of(SUBPROGRAMS_PER_CHUNK) {
            flush(out);
        }
        let Some(locations) = &frame.values else {
            continue;
        };
        for (id, list) in locations.lists.iter().enumerate() {
            if list.ranges.is_empty() {
                continue;
            }
            if first {
                out.debug_section(format, "loc");
                out.label(format!("{prefix}debug_loc"));
                first = false;
            }
            let base = format!("{prefix}{}_begin", f.name);
            out.label(numbered_label(prefix, &f.name, "_dl", id));
            // Set a per-function base, including for -ffunction-sections.
            out.number(8, -1);
            out.integer(8, Expression::symbol(base.as_str()));
            for &(begin, end) in &list.ranges {
                for mark in [begin, end] {
                    let label = numbered_label(prefix, &f.name, "_dv", mark.index());
                    out.integer(8, Expression::difference(label, base.as_str()));
                }
                out.number(2, list.expression.len());
                out.bytes(&list.expression);
            }
            out.number(8, 0);
            out.number(8, 0);
        }
    }
}

pub(super) fn location(out: &mut impl Sink, format: Format, name: &str, id: usize) {
    let prefix = format.local();
    let list = numbered_label(prefix, name, "_dl", id);
    let offset = if format == Format::Elf {
        Expression::symbol(list)
    } else {
        Expression::difference(list, format!("{prefix}debug_loc"))
    };
    out.integer(4, offset);
}

pub(super) fn list_id(frame: &FrameDebug, id: usize) -> Option<usize> {
    let locations = frame.values.as_ref()?;
    let index = locations.by_variable[id]?;
    (!locations.lists[index].ranges.is_empty()).then_some(index)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_call_save_interrupts_the_register_range_and_shared_bindings_use_one_list() {
        let module = keel_ir::parse(
            r#"
dtype dt0 = base "int" signed 4
dtype dt1 = struct "Pair" 8 { "a" dt0 0, "b" dt0 4 }
decl @checkpoint()
func @demo(i32, i32) -> i32 {
    dvalue "a" dt0 v0 param 0
    dvalue "b" dt0 v1 param 1
    dvalue "copy" dt0 v0
    dvalue "both" dt1 v0, v1
block0(v0:i32, v1:i32):
    v2 = iadd v0, v1
    call @checkpoint()
    v3 = iadd v2, v1
    v4 = iadd v3, v0
    return v4
}
"#,
        )
        .unwrap();
        let f = &module.functions[0];
        let entry = f.entry_block().unwrap();
        let insts = f.block_insts(entry);
        let mut low = vec![None; f.num_values()];
        low[0] = Some(Loc::Reg(9));
        low[1] = Some(Loc::Stack(0));
        let mut alloc = Allocation {
            edits: Default::default(),
            order: vec![entry],
            locs: [low, vec![None; f.num_values()]],
            spill_slots: 2,
            callee_saved_used: Vec::new(),
            float_callee_saved_used: Vec::new(),
        };
        let call = alloc.edits.instruction_mut(insts[1]);
        call.before.push((Loc::Stack(1), Loc::Reg(9)));
        call.after.push((Loc::Reg(9), Loc::Stack(1)));
        let mut source = SourceLocations::default();
        let locations = source
            .plan_values(
                f,
                &alloc,
                &alloc.order,
                &Selection::default(),
                |r| r,
                64,
                |_| Some(-8),
            )
            .unwrap();
        assert_eq!(locations.by_variable, [Some(0), Some(1), Some(0), Some(2)]);
        assert_eq!(locations.lists[0].expression, [0x59]);
        assert_eq!(
            locations.lists[0].ranges,
            [(insts[0], insts[1]), (insts[2], insts[3])]
        );
        assert_eq!(locations.lists[1].expression, [0x91, 0x78]);
        assert_eq!(locations.lists[1].ranges, [(insts[0], insts[2])]);
        assert_eq!(
            locations.lists[2].expression,
            [0x59, 0x93, 4, 0x91, 0x78, 0x93, 4]
        );
        assert_eq!(locations.lists[2].ranges, [(insts[0], insts[1])]);
    }
}
