//! Control-flow graph edges and the dominator tree.
//!
//! Uses the iterative algorithm from Cooper, Harvey & Kennedy, "A Simple,
//! Fast Dominance Algorithm" (2001): walk blocks in reverse postorder and
//! intersect the dominators of each block's predecessors until nothing changes.

use crate::{Block, EntityRef, Function};
use std::cell::RefCell;

/// Arrays released by dropped graphs and trees, reused by the next
/// computation on the same thread. Passes rebuild these analyses for every
/// function, and reuse avoids most of their allocation.
#[derive(Default)]
struct Pool {
    ranges: Vec<Vec<(u32, u32)>>,
    blocks: Vec<Vec<Block>>,
    words: Vec<Vec<u32>>,
    idoms: Vec<Vec<Option<Block>>>,
}

thread_local! {
    static POOL: RefCell<Pool> = RefCell::new(Pool::default());
}

/// A cleared array from the pool, or a new one.
fn take<T>(list: fn(&mut Pool) -> &mut Vec<Vec<T>>) -> Vec<T> {
    POOL.try_with(|pool| list(&mut pool.borrow_mut()).pop())
        .ok()
        .flatten()
        .unwrap_or_default()
}

/// `len` copies of `value` in an array from the pool.
fn filled<T: Clone>(list: fn(&mut Pool) -> &mut Vec<Vec<T>>, len: usize, value: T) -> Vec<T> {
    let mut v = take(list);
    v.resize(len, value);
    v
}

fn give<T>(list: fn(&mut Pool) -> &mut Vec<Vec<T>>, mut v: Vec<T>) {
    // Eight arrays for each of four kinds retain at most 2 MiB per worker.
    // Drop outliers so a single large graph cannot pin its buffers indefinitely.
    if v.capacity() == 0 || v.capacity() * size_of::<T>() > 64 * 1024 {
        return;
    }
    v.clear();
    let _ = POOL.try_with(|pool| {
        let mut pool = pool.borrow_mut();
        let list = list(&mut pool);
        if list.len() < 8 {
            list.push(v);
        }
    });
}

fn ranges(pool: &mut Pool) -> &mut Vec<Vec<(u32, u32)>> {
    &mut pool.ranges
}

fn blocks(pool: &mut Pool) -> &mut Vec<Vec<Block>> {
    &mut pool.blocks
}

fn words(pool: &mut Pool) -> &mut Vec<Vec<u32>> {
    &mut pool.words
}

fn idoms(pool: &mut Pool) -> &mut Vec<Vec<Option<Block>>> {
    &mut pool.idoms
}

/// Predecessors and successors of each block, read from branch instructions.
/// Edge lists are packed into two arrays (no allocation per block): block
/// `b`'s successors are `succs[succ_range[b]]` and its predecessors
/// `preds[pred_start[b]..pred_start[b + 1]]`.
#[derive(Debug)]
pub struct ControlFlowGraph {
    succ_range: Vec<(u32, u32)>,
    succs: Vec<Block>,
    pred_start: Vec<u32>,
    preds: Vec<Block>,
}

impl ControlFlowGraph {
    /// Edges come from each block's last instruction. Only terminators branch,
    /// and the verifier rejects a terminator anywhere but at the end of its
    /// block, so this reads every edge of valid IR without visiting the body.
    pub fn compute(func: &Function) -> Self {
        let n = func.num_blocks();
        let mut succ_range = filled(ranges, n, (0, 0));
        let mut succs = take(blocks);
        succs.reserve(2 * n);
        let mut pred_start = filled(words, n + 1, 0u32);
        let mut seen = Vec::new();
        for block in func.blocks() {
            let start = succs.len();
            if let Some(&term) = func.block_insts(block).last() {
                let mut add = |dest: Block| {
                    succs.push(dest);
                    pred_start[dest.index() + 1] += 1;
                };
                match func.inst_data(term).branch_dests() {
                    [] => {}
                    [a] => add(a.block),
                    [a, b] => {
                        add(a.block);
                        if a.block != b.block {
                            add(b.block);
                        }
                    }
                    dests => {
                        // Only switches need a table to deduplicate in linear time.
                        if seen.is_empty() {
                            seen = filled(idoms, n, None);
                        }
                        for dest in dests {
                            if seen[dest.block.index()].replace(block) != Some(block) {
                                add(dest.block);
                            }
                        }
                    }
                }
            }
            succ_range[block.index()] = (index_u32(start), index_u32(succs.len()));
        }
        give(idoms, seen);
        let total = crate::entity::list_cursors(&mut pred_start);
        let mut preds = filled(blocks, total, Block::new(0));
        for block in func.blocks() {
            let (start, end) = succ_range[block.index()];
            for &succ in &succs[start as usize..end as usize] {
                let slot = &mut pred_start[succ.index() + 1];
                preds[*slot as usize] = block;
                *slot += 1;
            }
        }
        Self {
            succ_range,
            succs,
            pred_start,
            preds,
        }
    }

    /// Reachable blocks in reverse postorder, without computing dominators.
    /// Successor traversal matches [`DominatorTree::compute`], so callers may
    /// use this order for instruction numbering and assembly emission.
    pub fn reverse_postorder(&self, func: &Function) -> Vec<Block> {
        let Some(entry) = func.entry_block() else {
            return Vec::new();
        };
        let mut visited = filled(words, func.num_blocks(), 0u32);
        let order = self.traverse(entry, &mut visited);
        give(words, visited);
        order
    }

    fn traverse(&self, entry: Block, visited: &mut [u32]) -> Vec<Block> {
        let mut order = take(blocks);
        order.reserve(visited.len());
        // DFS stack of (block, next successor) pairs.
        let mut stack = take(ranges);
        stack.push((entry.index() as u32, 0));
        visited[entry.index()] = 1;
        while let Some((block, next)) = stack.last_mut() {
            let block = Block::new(*block as usize);
            if let Some(&succ) = self.succs(block).get(*next as usize) {
                *next += 1;
                if visited[succ.index()] == 0 {
                    visited[succ.index()] = 1;
                    stack.push((succ.index() as u32, 0));
                }
            } else {
                order.push(block);
                stack.pop();
            }
        }
        give(ranges, stack);
        order.reverse();
        order
    }

    /// Releases spare capacity, for a graph kept for a long time. Arrays
    /// from the reuse pool may be sized for a much larger function.
    pub fn shrink_to_fit(&mut self) {
        self.succ_range.shrink_to_fit();
        self.succs.shrink_to_fit();
        self.pred_start.shrink_to_fit();
        self.preds.shrink_to_fit();
    }

    pub fn preds(&self, block: Block) -> &[Block] {
        let i = block.index();
        &self.preds[self.pred_start[i] as usize..self.pred_start[i + 1] as usize]
    }

    pub fn succs(&self, block: Block) -> &[Block] {
        let (start, end) = self.succ_range[block.index()];
        &self.succs[start as usize..end as usize]
    }
}

impl Drop for ControlFlowGraph {
    fn drop(&mut self) {
        give(ranges, std::mem::take(&mut self.succ_range));
        give(blocks, std::mem::take(&mut self.succs));
        give(words, std::mem::take(&mut self.pred_start));
        give(blocks, std::mem::take(&mut self.preds));
    }
}

fn index_u32(index: usize) -> u32 {
    u32::try_from(index).expect("CFG edge count overflow")
}

/// Above this many predecessors, finding the common dominator marks the blocks
/// it passes.
const FEW_PREDS: usize = 4;

#[derive(Debug)]
pub struct DominatorTree {
    /// Reachable blocks in reverse postorder; the entry block comes first.
    rpo: Vec<Block>,
    /// Position in `rpo` plus one; 0 means unreachable.
    rpo_number: Vec<u32>,
    /// Immediate dominator. `None` for the entry and unreachable blocks.
    idom: Vec<Option<Block>>,
}

impl DominatorTree {
    pub fn compute(func: &Function, cfg: &ControlFlowGraph) -> Self {
        let n = func.num_blocks();
        let mut tree = Self {
            rpo: Vec::new(),
            rpo_number: filled(words, n, 0),
            idom: filled(idoms, n, None),
        };
        let Some(entry) = func.entry_block() else {
            return tree;
        };
        // Reuse the visited marks. Unreachable blocks keep number zero.
        tree.rpo = cfg.traverse(entry, &mut tree.rpo_number);
        for (i, &block) in tree.rpo.iter().enumerate() {
            tree.rpo_number[block.index()] = i as u32 + 1;
        }

        // The entry dominates itself while iterating; reset to `None` at the end.
        tree.idom[entry.index()] = Some(entry);
        let mut marks = Vec::new();
        let mut mark = 0;
        let mut common = |tree: &Self, preds: &[Block]| {
            if preds.len() > FEW_PREDS {
                if marks.is_empty() {
                    marks = filled(words, n, 0);
                }
                mark += 1;
                tree.intersect_all(preds, &mut marks, mark)
            } else {
                preds
                    .iter()
                    .copied()
                    .filter(|pred| tree.idom[pred.index()].is_some())
                    .reduce(|a, b| tree.intersect(a, b))
            }
        };

        // The first pass sees every forward predecessor. Only joins with a
        // later predecessor can need a correction. A sole predecessor must
        // be the immediate dominator of its reachable non-entry block.
        let mut pending = take(blocks);
        for &block in &tree.rpo[1..] {
            let preds = cfg.preds(block);
            if let &[pred] = preds {
                tree.idom[block.index()] = Some(pred);
                continue;
            }
            let parent = common(&tree, preds);
            tree.idom[block.index()] = parent;
            if parent != Some(entry)
                && preds
                    .iter()
                    .any(|&p| tree.idom[p.index()].is_none() && tree.is_reachable(p))
            {
                pending.push(block);
            }
        }
        // For a natural loop the back edge leaves the common dominator
        // unchanged. If a correction occurs, revisit all joins in RPO
        // since a changed ancestor can affect a later intersection.
        let mut work = pending.as_slice();
        loop {
            let mut changed = false;
            for &block in work {
                let preds = cfg.preds(block);
                if preds.len() < 2 || tree.idom[block.index()] == Some(entry) {
                    continue;
                }
                let parent = common(&tree, preds);
                if parent != tree.idom[block.index()] {
                    tree.idom[block.index()] = parent;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
            work = &tree.rpo[1..];
        }
        give(blocks, pending);
        if !marks.is_empty() {
            give(words, marks);
        }
        tree.idom[entry.index()] = None;
        tree
    }

    /// Releases spare capacity, like [`ControlFlowGraph::shrink_to_fit`].
    pub fn shrink_to_fit(&mut self) {
        self.rpo.shrink_to_fit();
        self.rpo_number.shrink_to_fit();
        self.idom.shrink_to_fit();
    }

    fn intersect(&self, mut a: Block, mut b: Block) -> Block {
        while a != b {
            while self.rpo_number[a.index()] > self.rpo_number[b.index()] {
                a = self.idom[a.index()].expect("processed block has an idom");
            }
            while self.rpo_number[b.index()] > self.rpo_number[a.index()] {
                b = self.idom[b.index()].expect("processed block has an idom");
            }
        }
        a
    }

    /// The deepest block dominating all of `preds` that have an immediate
    /// dominator so far. A walk stops where an earlier one passed, so each
    /// block is visited once even when many predecessors share a long chain.
    /// `marks` holds no `mark` yet.
    fn intersect_all(&self, preds: &[Block], marks: &mut [u32], mark: u32) -> Option<Block> {
        let mut common: Option<Block> = None;
        for &pred in preds {
            if self.idom[pred.index()].is_none() {
                continue;
            }
            let Some(top) = &mut common else {
                marks[pred.index()] = mark;
                common = Some(pred);
                continue;
            };
            let mut block = pred;
            while marks[block.index()] != mark {
                let up = |b: Block| self.idom[b.index()].expect("processed block has an idom");
                if self.rpo_number[block.index()] > self.rpo_number[top.index()] {
                    marks[block.index()] = mark;
                    block = up(block);
                } else {
                    *top = up(*top);
                    marks[top.index()] = mark;
                }
            }
        }
        common
    }

    /// The deepest block dominating both `a` and `b`, which must be
    /// reachable.
    pub fn common_dominator(&self, a: Block, b: Block) -> Block {
        assert!(self.is_reachable(a) && self.is_reachable(b));
        self.intersect(a, b)
    }

    /// Children of each block in the dominator tree, in reverse postorder.
    pub fn children(&self) -> DominatorChildren {
        let mut start = vec![0u32; self.idom.len() + 1];
        for &block in &self.rpo {
            if let Some(idom) = self.idom[block.index()] {
                start[idom.index() + 1] += 1;
            }
        }
        let total = crate::entity::list_cursors(&mut start);
        let mut children = vec![Block::new(0); total];
        for &block in &self.rpo {
            if let Some(idom) = self.idom[block.index()] {
                let slot = &mut start[idom.index() + 1];
                children[*slot as usize] = block;
                *slot += 1;
            }
        }
        DominatorChildren { start, children }
    }

    pub fn is_reachable(&self, block: Block) -> bool {
        self.rpo_number[block.index()] != 0
    }

    pub fn idom(&self, block: Block) -> Option<Block> {
        self.idom[block.index()]
    }

    /// Reachable blocks in reverse postorder.
    pub fn rpo(&self) -> &[Block] {
        &self.rpo
    }

    /// Whether every path from the entry to `b` passes through `a`.
    /// A block dominates itself. Unreachable blocks dominate nothing.
    pub fn dominates(&self, a: Block, mut b: Block) -> bool {
        if !self.is_reachable(a) || !self.is_reachable(b) {
            return false;
        }
        // Walk up from `b`; dominators always have smaller RPO numbers.
        while self.rpo_number[b.index()] > self.rpo_number[a.index()] {
            b = self.idom[b.index()].expect("non-entry reachable block has an idom");
        }
        a == b
    }
}

impl Drop for DominatorTree {
    fn drop(&mut self) {
        give(blocks, std::mem::take(&mut self.rpo));
        give(words, std::mem::take(&mut self.rpo_number));
        give(idoms, std::mem::take(&mut self.idom));
    }
}

/// Dominator-tree children packed into one array; index by parent block.
#[derive(Debug)]
pub struct DominatorChildren {
    start: Vec<u32>,
    children: Vec<Block>,
}

impl std::ops::Index<Block> for DominatorChildren {
    type Output = [Block];

    fn index(&self, block: Block) -> &[Block] {
        let i = block.index();
        &self.children[self.start[i] as usize..self.start[i + 1] as usize]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cfg_rpo_preserves_successor_order_loops_and_reachability() {
        let module = crate::parse(
            "\
            func @f(i8) -> i64 {
            block0(v0: i8):
                brif v0, block1, block2
            block1:
                brif v0, block3, block1
            block2:
                jump block3
            block3:
                v1 = iconst.i64 7
                return v1
            block4:
                jump block1
            }",
        )
        .unwrap();
        let func = &module.functions[0];
        let cfg = ControlFlowGraph::compute(func);
        let expected: Vec<_> = [0, 2, 1, 3].map(Block::new).into();
        assert_eq!(cfg.reverse_postorder(func), expected);
        let dom = DominatorTree::compute(func, &cfg);
        assert_eq!(dom.rpo(), expected);
        assert_eq!(dom.idom(Block::new(3)), Some(Block::new(0)));
        assert!(!dom.is_reachable(Block::new(4)));
    }

    /// Dominance is what its definition says: removing `a` cuts `b` off from
    /// the entry. The graphs mix long chains, shared exits and back edges.
    #[test]
    fn dominators_match_reachability() {
        use std::fmt::Write;
        let mut state = 0x9e37_79b9_u32;
        let mut random = |n: usize| {
            state = state.wrapping_mul(0x0019_660d).wrapping_add(0x3c6e_f35f);
            (state >> 16) as usize % n
        };
        for n in [6, 12, 24, 24, 24, 40, 40] {
            let mut source =
                "func @f(i8) {\nblock0(v0: i8):\n brif v0, block1, block2\n".to_owned();
            for b in 1..n {
                // Most blocks continue the chain and leave for a shared exit.
                let next = if b + 1 < n { b + 1 } else { 1 };
                let other = match random(8) {
                    0 => 1 + random(n - 1),
                    k => n - 1 - k % 3,
                };
                writeln!(source, "block{b}:\n brif v0, block{next}, block{other}").unwrap();
            }
            source.push_str("}\n");
            let module = crate::parse(&source).unwrap();
            let f = &module.functions[0];
            let cfg = ControlFlowGraph::compute(f);
            let dom = DominatorTree::compute(f, &cfg);
            for a in f.blocks() {
                let mut seen = vec![false; n];
                let mut work = vec![f.entry_block().unwrap()];
                while let Some(b) = work.pop() {
                    if b != a && !std::mem::replace(&mut seen[b.index()], true) {
                        work.extend(cfg.succs(b));
                    }
                }
                for b in f.blocks().filter(|&b| dom.is_reachable(b)) {
                    assert_eq!(dom.dominates(a, b), !seen[b.index()], "{a} {b}\n{source}");
                }
            }
        }
    }

    /// The packed edge lists hold exactly what per-block lists built the
    /// original way do, in the same order: duplicate destinations, edges
    /// from blocks out of index order, unreachable and removed blocks.
    #[test]
    fn packed_edges_match_per_block_lists() {
        let module = crate::parse(
            "\
            func @f(i8, i64) -> i64 {
            block0(v0: i8, v1: i64):
                brif v0, block3, block1
            block3:
                switch v1, block2, [1: block1, 2: block2, 3: block5, 4: block1]
            block1:
                brif v0, block1, block1
            block2:
                brif v0, block4, block3
            block5:
                jump block2
            block4:
                return v1
            block6:
                jump block4
            }",
        )
        .unwrap();
        let mut func = module.functions[0].clone();
        let check = |func: &Function| {
            let n = func.num_blocks();
            let (mut preds, mut succs) = (vec![Vec::new(); n], vec![Vec::new(); n]);
            for block in func.blocks() {
                for &inst in func.block_insts(block) {
                    for dest in func.inst_data(inst).branch_dests() {
                        if !succs[block.index()].contains(&dest.block) {
                            succs[block.index()].push(dest.block);
                            preds[dest.block.index()].push(block);
                        }
                    }
                }
            }
            let cfg = ControlFlowGraph::compute(func);
            for b in 0..n {
                assert_eq!(cfg.preds(Block::new(b)), &preds[b][..], "preds of block{b}");
                assert_eq!(cfg.succs(Block::new(b)), &succs[b][..], "succs of block{b}");
            }
            assert!(
                preds.iter().any(|p| p.len() > 2),
                "exercise several predecessors"
            );
        };
        check(&func);
        func.remove_block(Block::new(6));
        check(&func);
    }

    #[test]
    fn wide_switches_deduplicate_per_source_in_first_occurrence_order() {
        use std::fmt::Write;
        let cases = (0..512)
            .map(|i| format!("{i}: block{}", 256 - i % 256))
            .collect::<Vec<_>>()
            .join(", ");
        let mut source = format!(
            "func @f(i64) {{\nblock0(v0: i64):\n switch v0, block256, [{cases}]\nblock257:\n switch v0, block128, [{cases}]\n"
        );
        for i in 1..=256 {
            writeln!(source, "block{i}:\n return").unwrap();
        }
        source.push_str("}\n");
        let module = crate::parse(&source).unwrap();
        let f = &module.functions[0];
        let cfg = ControlFlowGraph::compute(f);
        let blocks: Vec<_> = f.blocks().collect();
        let targets = &blocks[2..];
        let expected: Vec<_> = targets.iter().copied().rev().collect();
        assert_eq!(cfg.succs(blocks[0]), expected);
        let default = targets[127];
        let second: Vec<_> = std::iter::once(default)
            .chain(expected.iter().copied().filter(|b| *b != default))
            .collect();
        assert_eq!(cfg.succs(blocks[1]), second);
        for &dest in targets {
            assert_eq!(cfg.preds(dest), &blocks[..2], "{dest}");
        }
    }

    #[test]
    fn batched_block_removal_matches_one_at_a_time() {
        let module = crate::parse(
            "\
            func @f(i8) {
            block0(v0: i8):
                return
            block1:
                jump block2
            block2:
                jump block1
            block3:
                return
            block4:
                jump block3
            }",
        )
        .unwrap();
        let mut one = module.functions[0].clone();
        let mut batch = one.clone();
        let dead = [1, 4, 2, 4].map(Block::new);
        for block in dead {
            one.remove_block(block);
        }
        batch.remove_blocks(&dead);
        assert_eq!(one.to_string(), batch.to_string());
        assert_eq!(batch.blocks().collect::<Vec<_>>(), [0, 3].map(Block::new));
        assert!(!batch.is_block_inserted(Block::new(2)));
        let cfg = ControlFlowGraph::compute(&batch);
        assert!(cfg.preds(Block::new(3)).is_empty());
    }

    #[test]
    fn cfg_rpo_is_empty_without_an_entry() {
        let func = Function::new("empty", crate::Signature::new(&[], &[]));
        let cfg = ControlFlowGraph::compute(&func);
        assert!(cfg.reverse_postorder(&func).is_empty());
        assert!(DominatorTree::compute(&func, &cfg).rpo().is_empty());
    }
}
