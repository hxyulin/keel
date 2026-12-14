//! Finds the blocks of a caller that run only on the way to a trap or to a
//! call that does not return.
use keel_ir::{Block, BlockCall, EntityRef, Function, InstData};

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Unknown,
    /// On the traversal stack. Reaching it again closes a cycle.
    Visiting,
    Cold,
    /// Reaches a return or a cycle.
    Warm,
}

/// The cold blocks of one function, found on demand. A block is cold when it
/// ends in a trap or holds a call that does not return, or when every
/// successor is cold. A cycle is never cold by itself, so a loop that only
/// leaves through a panic keeps its inlining.
///
/// The unwind destination of an invoke is not a successor: an exception does
/// not make the path that raised it warm. A block that only a landing pad
/// reaches is not cold either, although a cleanup ends in a call that resumes
/// unwinding and does not return. Such a block runs for every exception that
/// passes through the function, whatever its last instruction is.
pub(super) struct ColdBlocks {
    states: Vec<State>,
    stack: Vec<(Block, usize)>,
    /// Some callee is `noreturn`, so a block can end a path before a trap.
    noreturn_calls: bool,
    /// With a personality: the blocks that run without an exception.
    normal: Option<Vec<bool>>,
}

impl ColdBlocks {
    pub(super) fn new(f: &Function) -> Self {
        Self {
            states: vec![State::Unknown; f.num_blocks()],
            stack: Vec::new(),
            noreturn_calls: f.callees().any(|(_, callee)| callee.attrs.noreturn),
            normal: f.personality.as_ref().map(|_| normal_blocks(f)),
        }
    }

    /// Whether `block` is cold in a function that can still return. When the
    /// entry block is cold the whole function ends in a trap, as the body of
    /// a `noreturn` function or a `main` that calls `exit` does, and the trap
    /// says nothing about which of its blocks run rarely.
    pub(super) fn contains(&mut self, f: &Function, block: Block) -> bool {
        if self
            .normal
            .as_ref()
            .is_some_and(|normal| !normal[block.index()])
        {
            return false;
        }
        self.cold(f, block) && !f.entry_block().is_some_and(|entry| self.cold(f, entry))
    }

    fn cold(&mut self, f: &Function, root: Block) -> bool {
        if self.states[root.index()] == State::Unknown {
            self.enter(f, root);
        }
        while let Some(&(block, next)) = self.stack.last() {
            let state = match successors(f, block).get(next) {
                None => State::Cold,
                Some(to) => match self.states[to.block.index()] {
                    State::Cold => {
                        self.stack.last_mut().expect("the stack has this block").1 += 1;
                        continue;
                    }
                    State::Unknown => {
                        self.enter(f, to.block);
                        continue;
                    }
                    State::Visiting | State::Warm => State::Warm,
                },
            };
            self.states[block.index()] = state;
            self.stack.pop();
        }
        self.states[root.index()] == State::Cold
    }

    fn enter(&mut self, f: &Function, block: Block) {
        self.states[block.index()] = if self.ends_path(f, block) {
            State::Cold
        } else if successors(f, block).is_empty() {
            State::Warm
        } else {
            self.stack.push((block, 0));
            State::Visiting
        };
    }

    /// Nothing runs after `block`. `call-contracts` ends such a block in a
    /// trap; before it runs, the call that does not return can be anywhere.
    fn ends_path(&self, f: &Function, block: Block) -> bool {
        let insts = f.block_insts(block);
        let noreturn = |func| f.callee(func).attrs.noreturn;
        match insts.last().map(|&last| f.inst_data(last)) {
            Some(InstData::Trap) => true,
            Some(InstData::ReturnCall { func, .. } | InstData::Invoke { func, .. })
                if noreturn(*func) =>
            {
                true
            }
            _ => {
                self.noreturn_calls
                    && insts.iter().any(|&inst| {
                        matches!(f.inst_data(inst), InstData::Call { func, .. } if noreturn(*func))
                    })
            }
        }
    }
}

/// The destinations that run after `block` without an exception.
fn successors(f: &Function, block: Block) -> &[BlockCall] {
    f.block_insts(block)
        .last()
        .map_or(&[], |&last| match f.inst_data(last) {
            data @ InstData::Invoke { .. } => &data.branch_dests()[..1],
            data => data.branch_dests(),
        })
}

/// The blocks that the entry block reaches without an unwind edge.
fn normal_blocks(f: &Function) -> Vec<bool> {
    let mut normal = vec![false; f.num_blocks()];
    let mut pending: Vec<_> = f.entry_block().into_iter().collect();
    while let Some(block) = pending.pop() {
        if !std::mem::replace(&mut normal[block.index()], true) {
            pending.extend(successors(f, block).iter().map(|to| to.block));
        }
    }
    normal
}
