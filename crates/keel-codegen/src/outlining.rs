//! Shared indexing and site selection for repeated machine sequences.
use keel_ir::dominators::{ControlFlowGraph, DominatorTree};
use keel_ir::fxhash::{FxHashMap, FxHashSet};
use keel_ir::loops::LoopInfo;
use keel_ir::{Block, Function, Module};
use std::collections::BTreeMap;
use std::hash::Hash;
use std::ops::Range;

/// Assign IDs in encounter order. A key extends a previously indexed prefix
/// or suffix by one instruction, so an entire sequence need not be copied.
pub(crate) struct Groups<K, G, I = usize> {
    ids: FxHashMap<K, I>,
    values: Vec<G>,
}

impl<K, G, I> Default for Groups<K, G, I> {
    fn default() -> Self {
        Self {
            ids: FxHashMap::default(),
            values: Vec::new(),
        }
    }
}

impl<K: Eq + Hash, G, I: Copy + TryFrom<usize> + TryInto<usize>> Groups<K, G, I> {
    pub(crate) fn intern(&mut self, key: K, create: impl FnOnce() -> G) -> (I, &mut G) {
        let id = *self.ids.entry(key).or_insert_with(|| {
            let id = I::try_from(self.values.len())
                .ok()
                .expect("outline group index");
            self.values.push(create());
            id
        });
        (
            id,
            &mut self.values[id.try_into().ok().expect("outline group index")],
        )
    }

    pub(crate) fn finish(self) -> Vec<G> {
        self.values
    }
}

pub(crate) fn savings(original: usize, replacement: usize, helper: usize, sites: usize) -> usize {
    (original.saturating_sub(replacement) * sites).saturating_sub(helper)
}

pub(crate) fn external_names(module: &Module) -> impl Iterator<Item = &str> {
    module
        .decls
        .iter()
        .map(|decl| decl.name.as_str())
        .chain(module.data.iter().map(|data| data.name.as_str()))
}

pub(crate) fn fresh_name(names: &FxHashSet<&str>, prefix: &str, next: &mut usize) -> String {
    loop {
        let label = format!("{prefix}{next}");
        *next += 1;
        if !names.contains(label.as_str()) {
            return label;
        }
    }
}

pub(crate) fn loop_blocks<T: Eq + Hash>(
    func: &Function,
    inside: bool,
    name: impl FnMut(Block) -> T,
) -> FxHashSet<T> {
    let cfg = ControlFlowGraph::compute(func);
    let dom = DominatorTree::compute(func, &cfg);
    let loops = LoopInfo::compute(func, &cfg, &dom);
    dom.rpo()
        .iter()
        .copied()
        .filter(|&block| (loops.depth(block) != 0) == inside)
        .map(name)
        .collect()
}

/// Check overlap with a set of disjoint, nonempty spans.
pub(crate) fn overlaps<T>(
    used: &BTreeMap<usize, T>,
    range: &Range<usize>,
    end: impl FnOnce(&T) -> usize,
) -> bool {
    used.range(..range.end)
        .next_back()
        .is_some_and(|(_, span)| end(span) > range.start)
}

/// Within each function sites arrive in offset order. Keep the first disjoint
/// occurrence after excluding spans an earlier candidate has already claimed.
pub(crate) fn retain_disjoint<T>(
    sites: &mut Vec<T>,
    mut position: impl FnMut(&T) -> (usize, Range<usize>),
    mut occupied: impl FnMut(usize, &Range<usize>) -> bool,
) {
    let mut previous = None;
    sites.retain(|site| {
        let (function, range) = position(site);
        if previous.is_some_and(|(f, end)| f == function && end > range.start)
            || occupied(function, &range)
        {
            return false;
        }
        previous = Some((function, range.end));
        true
    });
}
