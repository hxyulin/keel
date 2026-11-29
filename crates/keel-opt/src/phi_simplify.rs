//! Eliminate block parameters whose incoming values are one dominating value.
//!
//! Self-referential loop edges are ignored only when a real incoming value
//! anchors the parameter. An unanchored cycle is not a copy. Every edge is
//! considered, including both arms of one branch and unreachable predecessors.

use crate::{incoming_edges::IncomingEdges, scratch::Scratch};
use keel_ir::dominators::DominatorTree;
use keel_ir::{Block, EntityRef, Function, Inst, Type, Value, ValueDef};

fn replacement(
    func: &Function,
    dom: &DominatorTree,
    block: Block,
    param: Value,
    index: usize,
    incoming: &[(Inst, usize)],
) -> Option<Value> {
    let resolved = func.resolve(param);
    if resolved != param {
        return Some(resolved);
    }
    let mut candidate = None;
    for &(branch, edge) in incoming {
        let arg = func.resolve(func.inst_data(branch).branch_dests()[edge].args[index]);
        if arg == param {
            continue;
        }
        if candidate.is_some_and(|value| value != arg) {
            return None;
        }
        candidate = Some(arg);
    }
    let candidate = candidate?;
    let definition = match func.value_def(candidate) {
        ValueDef::Result(inst, _) => func.inst_block(inst),
        ValueDef::Param(block, _) => block,
        ValueDef::Alias(_) => unreachable!("resolved"),
    };
    // A result defined inside this block cannot replace a parameter at its
    // entry. Requiring strict block dominance also prevents parameter cycles.
    (definition != block && dom.dominates(definition, block)).then_some(candidate)
}

pub fn run(func: &mut Function) -> bool {
    // Only parameters of blocks other than the entry are candidates.
    if func
        .blocks()
        .skip(1)
        .all(|b| func.block_params(b).is_empty())
    {
        return false;
    }
    let analysis = crate::analysis::get(func);
    let dom = &analysis.dom;
    // Record the blocks each value is passed to while indexing the edges.
    let mut users = UserLists::new(func.num_values());
    let incoming = IncomingEdges::new(func, |dest| {
        for &arg in &dest.args {
            users.push(func.resolve(arg), dest.block);
        }
    });
    // The entry's parameters are ABI arguments and must remain in place.
    let mut work: Scratch<Block> = Scratch::new();
    work.extend(dom.rpo().iter().copied().skip(1).rev());
    let mut queued = Scratch::filled(func.num_blocks(), false);
    for &block in &work {
        queued[block.index()] = true;
    }
    let mut changed = false;
    while let Some(block) = work.pop() {
        queued[block.index()] = false;
        for index in (0..func.block_params(block).len()).rev() {
            let param = func.block_params(block)[index];
            let Some(value) = replacement(func, dom, block, param, index, incoming.get(block))
            else {
                continue;
            };
            if func.resolve(param) == param {
                func.replace_all_uses(param, value);
            }
            func.remove_block_param(block, index);
            for &(branch, edge) in incoming.get(block) {
                func.remove_branch_arg(branch, edge, index);
            }
            // The parameter's users now pass `value`.
            let mut node = users.head[param.index()];
            while node != NIL {
                let (user, next) = users.nodes[node as usize];
                if Some(user) != func.entry_block()
                    && dom.is_reachable(user)
                    && !queued[user.index()]
                {
                    queued[user.index()] = true;
                    work.push(user);
                }
                node = next;
            }
            users.move_list(param, value);
            changed = true;
        }
    }
    changed
}

/// Find block parameters that always carry the same entry pointer, including
/// cycles that the local simplifier cannot reduce one parameter at a time.
pub(crate) fn forward_entry_pointers(func: &mut Function) -> bool {
    let Some(entry) = func.entry_block() else {
        return false;
    };
    if func
        .block_params(entry)
        .iter()
        .all(|&param| func.value_type(param) != Type::Ptr)
    {
        return false;
    }
    let analysis = crate::analysis::get(func);
    let blocks = analysis.dom.rpo();
    let mut origins = vec![Origin::Other; func.num_values()];
    for &param in func.block_params(entry) {
        if func.value_type(param) == Type::Ptr && func.resolve(param) == param {
            origins[param.index()] = Origin::Entry(param);
        }
    }
    let mut candidates = Vec::new();
    for &block in blocks.iter().skip(1) {
        for &param in func.block_params(block) {
            if func.value_type(param) == Type::Ptr && func.resolve(param) == param {
                origins[param.index()] = Origin::Pending;
                candidates.push(param);
            }
        }
    }
    if candidates.is_empty() {
        return false;
    }

    let mut outgoing = vec![None; func.num_values()];
    let mut edges = Vec::new();
    let mut work = Vec::new();
    let incoming = IncomingEdges::new(func, |dest| {
        for (&param, &arg) in func.block_params(dest.block).iter().zip(&dest.args) {
            if origins[param.index()] != Origin::Pending {
                continue;
            }
            let arg = func.resolve(arg);
            let first = &mut outgoing[arg.index()];
            if first.is_none() && origins[arg.index()] != Origin::Pending {
                work.push(arg);
            }
            edges.push((param, first.replace(edges.len())));
        }
    });
    if !incoming.get(entry).is_empty() {
        // A branch into the entry could rebind its parameters.
        return false;
    }

    propagate_origins(&outgoing, &edges, &mut origins, &mut work);
    for candidate in candidates {
        if origins[candidate.index()] == Origin::Pending {
            // An unanchored cycle cannot prove equality. Its users must
            // account for it even if they also have an entry argument.
            origins[candidate.index()] = Origin::Other;
            work.push(candidate);
        }
    }
    propagate_origins(&outgoing, &edges, &mut origins, &mut work);

    let mut changed = false;
    for &block in blocks.iter().skip(1) {
        for index in (0..func.block_params(block).len()).rev() {
            let param = func.block_params(block)[index];
            let Origin::Entry(arg) = origins[param.index()] else {
                continue;
            };
            func.replace_all_uses(param, arg);
            func.remove_block_param(block, index);
            for &(branch, edge) in incoming.get(block) {
                func.remove_branch_arg(branch, edge, index);
            }
            changed = true;
        }
    }
    changed
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Origin {
    Pending,
    Entry(Value),
    Other,
}

fn propagate_origins(
    outgoing: &[Option<usize>],
    edges: &[(Value, Option<usize>)],
    origins: &mut [Origin],
    work: &mut Vec<Value>,
) {
    while let Some(value) = work.pop() {
        let origin = origins[value.index()];
        let mut edge = outgoing[value.index()];
        while let Some(index) = edge {
            let (user, next) = edges[index];
            edge = next;
            let recorded = &mut origins[user.index()];
            let joined = if *recorded == Origin::Pending || *recorded == origin {
                origin
            } else {
                Origin::Other
            };
            if joined != *recorded {
                *recorded = joined;
                work.push(user);
            }
        }
    }
}

const NIL: u32 = u32::MAX;

/// For each value, the blocks it is passed to, in insertion order: linked
/// lists threaded through one node array instead of a vector per value.
struct UserLists {
    head: Scratch<u32>,
    tail: Scratch<u32>,
    /// (user, next node)
    nodes: Vec<(Block, u32)>,
}

impl UserLists {
    fn new(values: usize) -> Self {
        Self {
            head: Scratch::filled(values, NIL),
            tail: Scratch::filled(values, NIL),
            nodes: Vec::new(),
        }
    }

    fn push(&mut self, value: Value, user: Block) {
        let node = u32::try_from(self.nodes.len()).expect("user list overflow");
        self.nodes.push((user, NIL));
        self.link(value, node, node);
    }

    /// Appends the chained nodes `first..=last` to `value`'s list.
    fn link(&mut self, value: Value, first: u32, last: u32) {
        let v = value.index();
        match self.tail[v] {
            NIL => self.head[v] = first,
            tail => self.nodes[tail as usize].1 = first,
        }
        self.tail[v] = last;
    }

    /// Empties `from`'s list onto the end of `to`'s.
    fn move_list(&mut self, from: Value, to: Value) {
        let (first, last) = (self.head[from.index()], self.tail[from.index()]);
        self.head[from.index()] = NIL;
        self.tail[from.index()] = NIL;
        if first != NIL {
            self.link(to, first, last);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forwards_loop_pointers_with_one_entry_origin() {
        let mut module = keel_ir::parse(
            "func @cycle(ptr, ptr, i8 uext) -> i8 uext {
            block0(v0: ptr, v1: ptr, v2: i8):
                jump block1(v0, v1)
            block1(v3: ptr, v4: ptr):
                brif v2, block2(v3, v4), block3(v3, v4)
            block2(v5: ptr, v6: ptr):
                jump block1(v5, v0)
            block3(v7: ptr, v8: ptr):
                v9 = icmp.eq v7, v8
                return v9
            }",
        )
        .unwrap();
        let func = &mut module.functions[0];
        let entry = func.entry_block().unwrap();
        let original = func.block_params(entry)[0];
        let forwarded: Vec<_> = func
            .blocks()
            .skip(1)
            .map(|block| func.block_params(block)[0])
            .collect();
        assert!(forward_entry_pointers(func));
        assert!(
            forwarded
                .iter()
                .all(|&param| func.resolve(param) == original)
        );
        assert!(
            func.blocks()
                .skip(1)
                .all(|block| func.block_params(block).len() == 1)
        );
        keel_ir::verify_module(&module).unwrap();
    }
}
