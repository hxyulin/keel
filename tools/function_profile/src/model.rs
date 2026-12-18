use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::collections::HashMap;

#[derive(Clone, Copy)]
struct Line {
    tag: u64,
    issued: u64,
}

pub struct Cache {
    sets: Vec<Vec<Line>>,
    line: u64,
    ways: usize,
}

impl Cache {
    pub fn new(bytes: usize, line: usize, ways: usize) -> Result<Self> {
        ensure!(
            line > 0
                && ways > 0
                && bytes > 0
                && bytes.is_multiple_of(line)
                && (bytes / line).is_multiple_of(ways),
            "invalid cache geometry"
        );
        let mut sets = Vec::new();
        sets.try_reserve_exact(bytes / line / ways)?;
        sets.resize_with(bytes / line / ways, Vec::new);
        Ok(Self {
            sets,
            line: line as u64,
            ways,
        })
    }

    // Reserve the way at issue. Accesses update recency but never defer completion.
    // Return the age of the original request, or None for a new line request.
    pub fn access(
        &mut self,
        address: u64,
        last: u64,
        step: u64,
        mut visit: impl FnMut(Option<u64>),
    ) {
        for tag in address / self.line..=last / self.line {
            let index = (tag % self.sets.len() as u64) as usize;
            let set = &mut self.sets[index];
            if let Some(i) = set.iter().position(|entry| entry.tag == tag) {
                let entry = set[i];
                set[..=i].rotate_right(1);
                visit(Some(step - entry.issued));
            } else {
                if set.len() == self.ways {
                    set.pop();
                }
                set.insert(0, Line { tag, issued: step });
                visit(None);
            }
        }
    }
}

pub struct Predictor {
    table: Vec<u8>,
    history: u64,
    mask: u64,
    width: u32,
    pub misses: u64,
}

impl Predictor {
    pub fn new(count: usize, bits: u32) -> Result<Self> {
        ensure!(count > 0 && bits <= 64, "invalid branch predictor geometry");
        let mut table = Vec::new();
        table.try_reserve_exact(count)?;
        table.resize(count, 1);
        Ok(Self {
            table,
            history: 0,
            mask: ((1u128 << bits) - 1) as u64,
            width: count.next_power_of_two().ilog2().max(1),
            misses: 0,
        })
    }

    pub fn observe(&mut self, pc: u64, taken: bool) -> bool {
        let mut index = pc >> 2;
        let mut history = self.history;
        while history != 0 {
            index ^= history & ((1 << self.width) - 1);
            history >>= self.width;
        }
        let slot = index as usize % self.table.len();
        let counter = &mut self.table[slot];
        let missed = (*counter >= 2) != taken;
        self.misses += u64::from(missed);
        *counter = if taken {
            (*counter + 1).min(3)
        } else {
            counter.saturating_sub(1)
        };
        self.history = ((self.history << 1) | u64::from(taken)) & self.mask;
        missed
    }
}

#[derive(Default)]
pub struct Counts {
    total: u64,
    misses: u64,
    sites: HashMap<u64, (u64, u64)>,
}

impl Counts {
    pub fn record(&mut self, pc: u64, miss: bool) {
        self.total += 1;
        if miss {
            self.misses += 1;
            self.sites.entry(pc).or_insert((0, self.total)).0 += 1;
        }
    }

    pub fn report(&self) -> Value {
        let mut sites: Vec<_> = self.sites.iter().collect();
        // Equal counts retain the order of first miss, including on replay.
        sites.sort_unstable_by_key(|&(_, &(n, order))| (std::cmp::Reverse(n), order));
        let top: Vec<_> = sites
            .into_iter()
            .take(5)
            .map(|(&pc, &(n, _))| (pc, n))
            .collect();
        json!({"total": self.total, "misses": self.misses, "top": top})
    }
}

pub const MAX_WINDOW: u64 = 512;
const WINDOWS: [u64; 10] = [0, 2, 4, 8, 16, 32, 64, 128, 256, MAX_WINDOW];

pub struct Data {
    counts: Counts,
    fills: u64,
    // Distances to the original miss allow every fill window to share one LRU pass.
    ages: [u64; MAX_WINDOW as usize + 1],
}

impl Data {
    pub fn new() -> Self {
        Self {
            counts: Counts::default(),
            fills: 0,
            ages: [0; MAX_WINDOW as usize + 1],
        }
    }

    pub fn record(&mut self, pc: u64, age: Option<u64>, window: u64) {
        if let Some(age) = age {
            if age <= MAX_WINDOW {
                self.ages[age as usize] += 1;
            }
        } else {
            self.fills += 1;
        }
        self.counts.record(pc, age.is_none_or(|age| age <= window));
    }

    pub fn report(&self) -> Value {
        let mut result = self.counts.report();
        result["fills"] = self.fills.into();
        result["merged"] = (self.counts.misses - self.fills).into();
        result
    }

    pub fn sweep(&self) -> Vec<(u64, u64)> {
        WINDOWS
            .iter()
            .map(|&w| {
                (
                    w,
                    self.fills + self.ages.iter().take(w as usize + 1).sum::<u64>(),
                )
            })
            .collect()
    }
}
