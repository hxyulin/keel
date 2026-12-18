//! Stream PyQBDI event records. The driver resolves names and labels the resulting PCs.
mod model;

use anyhow::{Context, Result, ensure};
use model::{Cache, Counts, Data, MAX_WINDOW, Predictor};
use serde::Deserialize;
use serde_json::{Value, json};
use std::fs::File;
use std::io::{BufReader, Read};
use zip::ZipArchive;

#[derive(Deserialize)]
struct Config {
    cache: [usize; 3],
    page: usize,
    tlb_entries: usize,
    counters: usize,
    history_bits: u32,
    fill_window: u64,
    focus: Option<(u64, u128)>,
    candidates: Vec<(usize, u32)>,
}

struct Model {
    step: u64,
    config: Config,
    cache: Cache,
    tlb: Cache,
    branch: Predictor,
    candidates: Vec<Predictor>,
}

impl Model {
    fn new(config: Config) -> Result<Self> {
        let [bytes, line, ways] = config.cache;
        let span = config
            .page
            .checked_mul(config.tlb_entries)
            .context("invalid TLB size")?;
        ensure!(
            config.fill_window <= MAX_WINDOW,
            "maximum fill window is {MAX_WINDOW}"
        );
        Ok(Self {
            step: 0,
            cache: Cache::new(bytes, line, ways)?,
            tlb: Cache::new(span, config.page, config.tlb_entries)?,
            branch: Predictor::new(config.counters, config.history_bits)?,
            candidates: config
                .candidates
                .iter()
                .map(|&(n, b)| Predictor::new(n, b))
                .collect::<Result<_>>()?,
            config,
        })
    }

    fn run(&mut self, mut stream: impl Read, bytes: u64) -> Result<(Value, Data)> {
        // capture.py writes <QQI records: PC, address (or direction), byte size.
        const SIZE: usize = 20;
        ensure!(bytes.is_multiple_of(SIZE as u64), "truncated trace");
        let mut remaining = bytes;
        let mut buffer = vec![0u8; SIZE * 4096];
        // The untraced check between calls drains pending requests but retains tags.
        self.step += MAX_WINDOW + 1;
        for predictor in &mut self.candidates {
            predictor.misses = 0;
        }
        let mut data = Data::new();
        let mut pages = Counts::default();
        let mut branches = Counts::default();
        while remaining != 0 {
            let n = remaining.min(buffer.len() as u64) as usize;
            stream.read_exact(&mut buffer[..n])?;
            remaining -= n as u64;
            for record in buffer[..n].as_chunks::<SIZE>().0 {
                let pc = u64::from_le_bytes(record[..8].try_into().unwrap());
                let addr = u64::from_le_bytes(record[8..16].try_into().unwrap());
                let size = u32::from_le_bytes(record[16..].try_into().unwrap());
                let selected = self
                    .config
                    .focus
                    .is_none_or(|(lo, hi)| pc >= lo && u128::from(pc) < hi);
                if size == 0 {
                    ensure!(addr <= 1, "invalid branch outcome at {pc:#x}");
                    let missed = self.branch.observe(pc, addr == 1);
                    if selected {
                        branches.record(pc, missed);
                    }
                    for predictor in &mut self.candidates {
                        predictor.observe(pc, addr == 1);
                    }
                } else {
                    let last = addr
                        .checked_add(u64::from(size) - 1)
                        .context("access overflows address space")?;
                    self.step += 1;
                    self.cache.access(addr, last, self.step, |age| {
                        if selected {
                            data.record(pc, age, self.config.fill_window);
                        }
                    });
                    self.tlb.access(addr, last, self.step, |age| {
                        if selected {
                            pages.record(pc, age.is_none());
                        }
                    });
                }
            }
        }
        // Reading through EOF also checks the ZIP member's CRC.
        ensure!(stream.read(&mut [0])? == 0, "trace size mismatch");
        Ok((
            json!({"l1d": data.report(), "dtlb":pages.report(), "branch":branches.report()}),
            data,
        ))
    }
}

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let file = File::open(args.next().context("expected a trace file")?)?;
    let config = args.next().context("expected a model configuration")?;
    let mut model = Model::new(serde_json::from_str(
        config.to_str().context("invalid configuration")?,
    )?)?;
    let mut archive = ZipArchive::new(BufReader::new(file))?;
    let mut phase = |name: &str| {
        let stream = archive.by_name(name)?;
        let bytes = stream.size();
        model.run(stream, bytes)
    };
    let (cold, _) = phase("cold")?;
    let (repeat, data) = phase("repeat")?;
    let misses: Vec<_> = model.candidates.iter().map(|c| c.misses).collect();
    println!(
        "{}",
        json!({"rounds":[cold,repeat],"branches":misses,"windows":data.sweep()})
    );
    Ok(())
}

#[cfg(test)]
mod tests;
