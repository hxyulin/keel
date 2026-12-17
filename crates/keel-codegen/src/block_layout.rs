//! The order in which a function's blocks are emitted. The allocator keeps its
//! own numbering of the blocks and the homes that it chose.
use keel_ir::{Block, EntityRef, Function, InstData};
use std::cmp::Reverse;

mod estimate;

/// The emission order of the allocator's blocks: by the counts of a profile,
/// else by estimated frequencies if `estimate` allows them, else unchanged.
pub(crate) fn order(func: &Function, allocated: &[Block], estimate: bool) -> Vec<Block> {
    let placed = if func.profile.is_some() {
        by_counts(func, allocated)
    } else if estimate {
        estimate::by_frequency(func, allocated)
    } else {
        None
    };
    placed.unwrap_or_else(|| allocated.to_vec())
}

fn by_counts(func: &Function, order: &[Block]) -> Option<Vec<Block>> {
    let counts = func.profile.as_ref()?;
    let edges = &counts.edges;
    let &entry = order.first()?;
    if order.len() < 3 || counts.blocks.iter().all(|&count| count == 0) {
        return None;
    }
    let n = func.num_blocks();
    // Counts describe the CFG they were attached to. A function whose
    // blocks changed since then keeps the allocator's order.
    if counts.blocks.len() != n || edges.len() != n {
        return None;
    }
    let mut candidates = Vec::new();
    for (rank, &block) in order.iter().enumerate() {
        let Some(&term) = func.block_insts(block).last() else {
            continue;
        };
        let data = func.inst_data(term);
        if !matches!(data, InstData::Jump { .. } | InstData::Brif { .. }) {
            continue;
        }
        for (dest, &count) in data.branch_dests().iter().zip(&edges[block.index()]) {
            if count != 0 && dest.block != entry && block != dest.block {
                let existing = order.get(rank + 1) == Some(&dest.block);
                candidates.push((Reverse(count), Reverse(existing), rank, block, dest.block));
            }
        }
    }
    candidates.sort_unstable();
    let edges = candidates.into_iter().map(|(.., from, to)| (from, to));
    Some(chain(
        n,
        order,
        edges,
        counts.blocks.clone(),
        |block, hot| (block != entry, Reverse(hot)),
    ))
}

/// Joins blocks into fallthrough chains along `edges`, the most important
/// first, and orders the chains by `key` of their first block and the greatest
/// of their blocks' `heat`. Equal chains keep the order of their first blocks.
fn chain<H: Copy + PartialOrd, K: Ord>(
    num_blocks: usize,
    order: &[Block],
    edges: impl IntoIterator<Item = (Block, Block)>,
    mut heat: Vec<H>,
    key: impl Fn(Block, H) -> K,
) -> Vec<Block> {
    let mut next = vec![None; num_blocks];
    let mut prev = vec![None; num_blocks];
    let mut head: Vec<_> = (0..num_blocks).map(Block::new).collect();
    let mut tail = head.clone();
    for (from, to) in edges {
        let start = head[from.index()];
        let end = tail[to.index()];
        if next[from.index()].is_none() && prev[to.index()].is_none() && start != to {
            next[from.index()] = Some(to);
            prev[to.index()] = Some(from);
            tail[start.index()] = end;
            head[end.index()] = start;
            if heat[to.index()] > heat[start.index()] {
                heat[start.index()] = heat[to.index()];
            }
        }
    }
    let mut chains: Vec<_> = order
        .iter()
        .copied()
        .filter(|block| prev[block.index()].is_none())
        .collect();
    chains.sort_by_key(|&block| key(block, heat[block.index()]));
    let mut output = Vec::with_capacity(order.len());
    for start in chains {
        let mut block = Some(start);
        while let Some(current) = block {
            output.push(current);
            block = next[current.index()];
        }
    }
    debug_assert_eq!(output.len(), order.len());
    output
}
