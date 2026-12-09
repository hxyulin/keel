use keel_ir::{Block, EntityRef, Function, InstData};
use std::cmp::Reverse;

/// Build fallthrough chains, keeping the allocator's numbering and homes.
pub(crate) fn layout(func: &Function, order: Vec<Block>) -> Vec<Block> {
    let Some(counts) = &func.profile else {
        return order;
    };
    let edges = &counts.edges;
    let Some(&entry) = order.first() else {
        return order;
    };
    if order.len() < 3 || counts.blocks.iter().all(|&count| count == 0) {
        return order;
    }
    let n = func.num_blocks();
    // Counts describe the CFG they were attached to. A function whose
    // blocks changed since then keeps the allocator's order.
    if counts.blocks.len() != n || edges.len() != n {
        return order;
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
    let mut next = vec![None; n];
    let mut prev = vec![None; n];
    let mut head = (0..n).map(Block::new).collect::<Vec<_>>();
    let mut tail = head.clone();
    let mut hot = counts.blocks.clone();
    for (_, _, _, from, to) in candidates {
        let start = head[from.index()];
        let end = tail[to.index()];
        if next[from.index()].is_none() && prev[to.index()].is_none() && start != to {
            next[from.index()] = Some(to);
            prev[to.index()] = Some(from);
            tail[start.index()] = end;
            head[end.index()] = start;
            hot[start.index()] = hot[start.index()].max(hot[to.index()]);
        }
    }
    let mut chains = order
        .iter()
        .copied()
        .enumerate()
        .filter(|(_, block)| prev[block.index()].is_none())
        .collect::<Vec<_>>();
    chains
        .sort_unstable_by_key(|&(rank, block)| (block != entry, Reverse(hot[block.index()]), rank));
    let mut output = Vec::with_capacity(order.len());
    for (_, start) in chains {
        let mut block = Some(start);
        while let Some(current) = block {
            output.push(current);
            block = next[current.index()];
        }
    }
    debug_assert_eq!(output.len(), order.len());
    output
}
