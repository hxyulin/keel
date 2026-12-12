use crate::scratch::Scratch;
use keel_ir::{Block, BlockCall, EntityRef, Function, Inst, Value};

/// Syntactic edges into blocks with parameters, packed by destination in
/// layout and branch order. Duplicate edges and unreachable predecessors
/// still supply distinct arguments. Argument edits do not invalidate the index.
pub(crate) struct IncomingEdges {
    start: Scratch<u32>,
    edges: Scratch<(Inst, usize)>,
}

impl IncomingEdges {
    pub(crate) fn new(func: &Function, mut visit: impl FnMut(&BlockCall)) -> Self {
        let parameter_edges = || {
            func.blocks()
                .filter_map(|block| func.block_insts(block).last().copied())
                .flat_map(|inst| {
                    func.inst_data(inst)
                        .branch_dests()
                        .iter()
                        .enumerate()
                        .filter(|(_, dest)| !dest.args.is_empty())
                        .map(move |(edge, dest)| (inst, edge, dest))
                })
        };
        let mut start = Scratch::filled(func.num_blocks() + 1, 0u32);
        for (_, _, dest) in parameter_edges() {
            start[dest.block.index() + 1] += 1;
            visit(dest);
        }
        let total = keel_ir::entity::list_cursors(&mut start);
        let mut edges = Scratch::filled(total, (Inst::new(0), 0));
        if !edges.is_empty() {
            for (inst, edge, dest) in parameter_edges() {
                let slot = &mut start[dest.block.index() + 1];
                edges[*slot as usize] = (inst, edge);
                *slot += 1;
            }
        }
        Self { start, edges }
    }

    pub(crate) fn get(&self, block: Block) -> &[(Inst, usize)] {
        let index = block.index();
        &self.edges[self.start[index] as usize..self.start[index + 1] as usize]
    }
}

/// Decide in reverse parameter order so later replacements are visible to
/// earlier ones. Compact each list once, even on wide, interleaved joins.
pub(crate) fn prune_params(
    f: &mut Function,
    block: Block,
    incoming: &[(Inst, usize)],
    mut remove: impl FnMut(&mut Function, usize, Value) -> bool,
) -> bool {
    let n = f.block_params(block).len();
    let mut keep = None;
    for i in (0..n).rev() {
        let param = f.block_params(block)[i];
        if remove(f, i, param) {
            keep.get_or_insert_with(|| Scratch::filled(n, true))[i] = false;
        }
    }
    let Some(keep) = keep else { return false };
    f.retain_block_params(block, &keep);
    for &(branch, edge) in incoming {
        let mut mask = keep.iter();
        f.inst_data_mut(branch).branch_dests_mut()[edge]
            .args
            .retain(|_| *mask.next().unwrap());
    }
    true
}
