//! Block frequencies without a profile, from the shape of the function.
use super::chain;
use keel_ir::dominators::{ControlFlowGraph, DominatorTree};
use keel_ir::loops::LoopInfo;
use keel_ir::{Block, EntityRef, Function, InstData};

/// How often a branch takes an edge, relative to its other edges.
const USUAL: f64 = 124.0;
/// An edge that leaves the innermost loop of its branch.
const LOOP_EXIT: f64 = 4.0;
/// An edge to a block that only leads to a trap, a landing pad or a cold call.
const COLD: f64 = 1.0 / 1024.0;
/// An edge that the source marks as unlikely.
const UNLIKELY: f64 = 1.0 / 16.0;
/// The chance that a loop repeats is below one, so its blocks keep a
/// frequency.
const MAX_REPEAT: f64 = 1.0 - 1.0 / 256.0;
/// Blocks run less often than this per call of the function come last.
const RARE: f64 = 0.02;
/// A block that ends in a jump gains a little more from a successor placed
/// next to it than a conditional branch: it loses the jump.
const JUMP_GAIN: f64 = 1.05;

/// Joins the blocks on likely edges, and moves chains that rarely run behind
/// the others. The rest keeps the order it has.
pub(super) fn by_frequency(func: &Function, order: &[Block]) -> Option<Vec<Block>> {
    let &entry = order.first()?;
    if order.len() < 3 {
        return None;
    }
    let cfg = ControlFlowGraph::compute(func);
    let shape = Shape::new(func, &cfg, order);
    let probability = shape.probabilities(func);
    let frequency = shape.frequencies(&probability);
    let mut candidates = Vec::new();
    for (rank, &block) in order.iter().enumerate() {
        let gain = match func.block_insts(block).last().map(|&i| func.inst_data(i)) {
            Some(InstData::Jump { .. } | InstData::Invoke { .. }) => JUMP_GAIN,
            Some(InstData::Brif { .. }) => 1.0,
            _ => continue,
        };
        for (&to, p) in cfg.succs(block).iter().zip(&probability[block.index()]) {
            if to != entry && to != block {
                let existing = order.get(rank + 1) == Some(&to);
                let weight = frequency[block.index()] * p * gain;
                candidates.push((weight, existing, block, to));
            }
        }
    }
    // Equal edges keep the order of their blocks.
    candidates.sort_by(|a, b| b.0.total_cmp(&a.0).then(b.1.cmp(&a.1)));
    let edges = candidates.into_iter().map(|(.., from, to)| (from, to));
    let key = |block, heat| (block != entry, heat < RARE);
    Some(chain(func.num_blocks(), order, edges, frequency, key))
}

struct Shape<'a> {
    cfg: &'a ControlFlowGraph,
    order: &'a [Block],
    /// The place of each block in `order`, which is a reverse postorder.
    position: Vec<usize>,
    cold: Vec<bool>,
    loops: LoopInfo,
    /// One more than the index of each block's innermost loop, or 0.
    inner: Vec<usize>,
    /// The same of each loop's parent, by one more than the loop's index.
    parent: Vec<usize>,
}

impl<'a> Shape<'a> {
    fn new(func: &Function, cfg: &'a ControlFlowGraph, order: &'a [Block]) -> Self {
        let n = func.num_blocks();
        let mut position = vec![usize::MAX; n];
        for (i, block) in order.iter().enumerate() {
            position[block.index()] = i;
        }
        let mut cold = vec![false; n];
        for &block in order.iter().rev() {
            let succs = cfg.succs(block);
            cold[block.index()] = ends_cold(func, block)
                || !succs.is_empty() && succs.iter().all(|s| cold[s.index()]);
        }
        let loops = LoopInfo::compute(func, cfg, &DominatorTree::compute(func, cfg));
        // Outer loops come first, so the last loop of a block is the innermost.
        let (mut inner, mut parent) = (vec![0; n], vec![0]);
        for (i, natural) in loops.loops().enumerate() {
            parent.push(inner[natural.header.index()]);
            for block in natural.blocks {
                inner[block.index()] = i + 1;
            }
        }
        Shape {
            cfg,
            order,
            position,
            cold,
            loops,
            inner,
            parent,
        }
    }

    /// Whether `block` is in loop `id`.
    fn within(&self, block: Block, id: usize) -> bool {
        let mut inner = self.inner[block.index()];
        while inner > id {
            inner = self.parent[inner];
        }
        inner == id
    }

    /// The chance of each successor of each block.
    fn probabilities(&self, func: &Function) -> Vec<Vec<f64>> {
        let mut all = vec![Vec::new(); self.position.len()];
        for &block in self.order {
            let id = self.inner[block.index()];
            let term = func.block_insts(block).last().map(|&i| func.inst_data(i));
            let dests = term.map_or(&[][..], |data| data.branch_dests());
            let succs = self.cfg.succs(block).iter();
            let weights: Vec<_> = succs
                .map(|&to| {
                    let hinted = |cold| dests.iter().any(|d| d.cold == cold && d.block == to);
                    if self.cold[to.index()] && !self.cold[block.index()] {
                        COLD
                    } else if id != 0 && !self.within(to, id) {
                        LOOP_EXIT
                    } else if hinted(true) && !hinted(false) {
                        UNLIKELY
                    } else {
                        USUAL
                    }
                })
                .collect();
            let total: f64 = weights.iter().sum();
            all[block.index()] = weights.into_iter().map(|w| w / total).collect();
        }
        all
    }

    /// How often each block runs per call of the function.
    fn frequencies(&self, probability: &[Vec<f64>]) -> Vec<f64> {
        // How often a header runs per entry of its loop; inner loops first.
        let mut repeats = vec![1.0; self.position.len()];
        let mut mass = vec![0.0; self.position.len()];
        let loops: Vec<_> = self.loops.loops().collect();
        for (i, natural) in loops.iter().enumerate().rev() {
            let mut blocks = natural.blocks.to_vec();
            blocks.sort_unstable_by_key(|b| self.position[b.index()]);
            for block in &blocks {
                mass[block.index()] = 0.0;
            }
            mass[natural.header.index()] = 1.0;
            let mut back = 0.0;
            for &block in &blocks {
                let runs = mass[block.index()] * repeats[block.index()];
                for (&to, p) in self
                    .cfg
                    .succs(block)
                    .iter()
                    .zip(&probability[block.index()])
                {
                    if to == natural.header {
                        back += runs * p;
                    } else if self.forward(block, to) && self.within(to, i + 1) {
                        mass[to.index()] += runs * p;
                    }
                }
            }
            repeats[natural.header.index()] = 1.0 / (1.0 - f64::min(back, MAX_REPEAT));
        }
        let mut frequency = vec![0.0; self.position.len()];
        frequency[self.order[0].index()] = 1.0;
        for &block in self.order {
            frequency[block.index()] *= repeats[block.index()];
            let runs = frequency[block.index()];
            for (&to, p) in self
                .cfg
                .succs(block)
                .iter()
                .zip(&probability[block.index()])
            {
                if self.forward(block, to) {
                    frequency[to.index()] += runs * p;
                }
            }
        }
        frequency
    }

    fn forward(&self, from: Block, to: Block) -> bool {
        self.position[to.index()] > self.position[from.index()]
    }
}

fn ends_cold(func: &Function, block: Block) -> bool {
    func.block_insts(block)
        .iter()
        .any(|&i| match func.inst_data(i) {
            InstData::Trap | InstData::LandingPad { .. } => true,
            InstData::Call { func: callee, .. }
            | InstData::Invoke { func: callee, .. }
            | InstData::ReturnCall { func: callee, .. } => {
                let attrs = &func.callee(*callee).attrs;
                attrs.noreturn || attrs.cold
            }
            _ => false,
        })
}
