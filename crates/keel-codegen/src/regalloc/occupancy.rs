//! Which general registers hold values inside a set of blocks.
use super::{Allocation, AllocationInput, ControlFlowGraph, Interval, Loc};
use keel_ir::{Block, EntityRef, Function, Value};

/// The first and last point of each block in the numbering of `order`.
pub(super) fn block_bounds(func: &Function, order: &[Block]) -> Vec<(u32, u32)> {
    let mut bounds = vec![(0, 0); func.num_blocks()];
    let mut slot = 0;
    for &block in order {
        let from = 2 * slot + 1;
        slot += 1 + func.block_insts(block).len() as u32;
        bounds[block.index()] = (from, 2 * slot - 1);
    }
    bounds
}

impl Interval {
    /// Whether the value is live anywhere in one of `ranges`.
    pub(super) fn touches(&self, ranges: &[(u32, u32)]) -> bool {
        ranges.iter().any(|&(start, end)| {
            let first = self.ranges.partition_point(|&(_, to)| to < start);
            self.ranges.get(first).is_some_and(|&(from, _)| from <= end)
        })
    }
}

struct Held {
    value: Value,
    from: u32,
    to: u32,
    /// The last point of this range and the ones before it.
    reach: u32,
}

/// The points where each general register holds a value in a finished
/// allocation. Registers of allocation edits are not recorded.
pub(crate) struct Occupancy {
    /// For each register, in the order of `from`.
    held: Vec<Vec<Held>>,
    bounds: Vec<(u32, u32)>,
}

impl Occupancy {
    pub(crate) fn new(
        input: &AllocationInput<'_>,
        cfg: &ControlFlowGraph,
        alloc: &Allocation,
    ) -> Self {
        let mut held: Vec<Vec<Held>> = (0..32).map(|_| Vec::new()).collect();
        for interval in input.intervals(cfg, &alloc.order) {
            if let Some(Loc::Reg(register)) = alloc.locs[interval.half][interval.value.index()]
                && let Some(list) = held.get_mut(usize::from(register))
            {
                list.extend(interval.ranges.iter().map(|&(from, to)| Held {
                    value: interval.value,
                    from,
                    to,
                    reach: to,
                }));
            }
        }
        for list in &mut held {
            list.sort_unstable_by_key(|range| (range.from, range.to));
            let mut reach = 0;
            for range in list {
                reach = reach.max(range.to);
                range.reach = reach;
            }
        }
        Self {
            held,
            bounds: block_bounds(input.func, &alloc.order),
        }
    }

    /// The points of `blocks`, with neighbours joined.
    pub(crate) fn points(&self, blocks: &[Block]) -> Vec<(u32, u32)> {
        let mut ranges: Vec<_> = blocks.iter().map(|b| self.bounds[b.index()]).collect();
        ranges.sort_unstable();
        ranges.dedup_by(|next, last| {
            let joined = next.0 <= last.1 + 2;
            if joined {
                last.1 = next.1;
            }
            joined
        });
        ranges
    }

    /// The point where `block` starts, at which values live into it and its
    /// parameters are held.
    pub(crate) fn entry(&self, block: Block) -> (u32, u32) {
        let (from, _) = self.bounds[block.index()];
        (from, from)
    }

    /// Whether `register` holds no value at any of `points`, other than those
    /// that `moved` accepts.
    pub(crate) fn is_free(
        &self,
        register: u8,
        points: &[(u32, u32)],
        moved: impl Fn(Value) -> bool,
    ) -> bool {
        let list = &self.held[usize::from(register)];
        points.iter().all(|&(start, end)| {
            let until = list.partition_point(|range| range.from <= end);
            (list[..until].iter().rev())
                .take_while(|range| range.reach >= start)
                .all(|range| range.to < start || moved(range.value))
        })
    }
}
