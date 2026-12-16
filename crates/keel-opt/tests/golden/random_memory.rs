//! Seeded random functions that work on stack slots and on the memory of two
//! pointer parameters, checked like the functions of `random_ir`.
//!
//! Slots hold integers and 16-byte vectors, which are also read and written
//! as words. Some slots reach a call, some only through a pointer that was
//! itself stored. Every slot has a value before its first read, and every
//! access is in bounds.

use super::differential::{Tally, compare};
use super::random_ir::{Gen, I64, TYPES, env};
use keel_opt::{OptimizationTier, VectorTarget};
use std::fmt::Write;

const DEFAULT_ITERS: u64 = 60;
const SLOTS: usize = 4;
const BYTES: usize = 32;
const SHAPES: [&str; 3] = ["i64x2", "i32x4", "i8x16"];

/// The passes that reason about memory, in an order that lets each one see
/// what the others leave.
const MEMORY: [&str; 12] = [
    "stack-forward",
    "stack-promote-large",
    "load-reuse",
    "memory-forward",
    "instcombine",
    "simplify-cfg",
    "gvn",
    "gcm",
    "stack-forward",
    "stack-promote-large",
    "load-reuse",
    "dce",
];

impl Gen {
    /// The start of a slot or of a parameter's memory.
    fn object(&mut self) -> u32 {
        let n = self.rng.below(SLOTS + 2);
        if n < 2 {
            return n as u32;
        }
        let base = self.value_id();
        self.line(&format!("v{base} = stack_addr ss{}", n - 2));
        base
    }

    /// An address with `width` bytes behind it in a random object.
    fn place(&mut self, width: usize) -> u32 {
        let base = self.object();
        self.within(base, width)
    }

    fn within(&mut self, base: u32, width: usize) -> u32 {
        // Half steps make some accesses overlap in part.
        let step = if self.rng.below(5) == 0 {
            width.div_ceil(2)
        } else {
            width
        };
        let last = (BYTES - width) / step;
        let offset = if self.rng.below(5) == 0 {
            let index = self.operand(I64);
            let mask = (last + 2).next_power_of_two() / 2 - 1;
            let mask = self.emit(I64, &format!("iconst.i64 {mask}"));
            let index = self.emit(I64, &format!("and v{index}, v{mask}"));
            let step = self.emit(I64, &format!("iconst.i64 {step}"));
            self.emit(I64, &format!("imul v{index}, v{step}"))
        } else {
            let offset = self.rng.below(last + 1) * step;
            if offset == 0 {
                return base;
            }
            self.emit(I64, &format!("iconst.i64 {offset}"))
        };
        let address = self.value_id();
        self.line(&format!("v{address} = ptradd v{base}, v{offset}"));
        address
    }

    fn flags(&mut self) -> &'static str {
        [
            "align 1 trap_ub ",
            "align 1 trap_ub ",
            "align 1 notrap trap_ub ",
            "align 1 notrap ",
            "align 1 ",
            "volatile align 1 ",
        ][self.rng.below(6)]
    }

    fn load(&mut self, ty: usize, address: u32) -> u32 {
        let flags = self.flags();
        self.emit(ty, &format!("load.{} {flags}v{address}", TYPES[ty]))
    }

    fn store(&mut self, value: u32, address: u32) {
        let flags = self.flags();
        self.line(&format!("store {flags}v{value}, v{address}"));
    }

    fn begin_slot(&mut self, slot: usize) {
        let base = self.value_id();
        self.line(&format!("v{base} = stack_addr ss{slot}"));
        self.line(&format!("intrinsic lifetime_start(v{base})"));
        for word in 0..BYTES / 8 {
            let value = self.operand(I64);
            let address = self.offset(base, 8 * word);
            self.store(value, address);
        }
    }

    fn offset(&mut self, base: u32, offset: usize) -> u32 {
        let offset = self.emit(I64, &format!("iconst.i64 {offset}"));
        let address = self.value_id();
        self.line(&format!("v{address} = ptradd v{base}, v{offset}"));
        address
    }
}

/// Writes a memory operation two times out of three.
fn memory_operation(g: &mut Gen) -> bool {
    match g.rng.below(18) {
        0..=2 => {
            let ty = g.rng.below(4);
            let address = g.place(1 << ty);
            g.load(ty, address);
        }
        3..=5 => {
            let ty = g.rng.below(4);
            let value = g.operand(ty);
            let address = g.place(1 << ty);
            g.store(value, address);
        }
        6 => {
            // Copy 16 bytes as two words or as a vector.
            let (from, to) = (g.place(16), g.place(16));
            if g.rng.below(2) == 0 {
                let shape = *g.rng.pick(&SHAPES);
                let (vector, flags) = (g.value_id(), g.flags());
                g.line(&format!("v{vector} = load.{shape} {flags}v{from}"));
                g.store(vector, to);
            } else {
                let (from_high, to_high) = (g.offset(from, 8), g.offset(to, 8));
                let words = [g.load(I64, from), g.load(I64, from_high)];
                g.store(words[0], to);
                g.store(words[1], to_high);
            }
        }
        7 => {
            let words = [g.operand(I64), g.operand(I64)];
            let vectors = [g.value_id(), g.value_id(), g.value_id()];
            let shape = *g.rng.pick(&SHAPES);
            g.line(&format!("v{} = vsplat.i64x2 v{}", vectors[0], words[0]));
            g.line(&format!(
                "v{} = vinsert v{}, v{}, 1",
                vectors[1], vectors[0], words[1]
            ));
            let value = if shape == "i64x2" {
                vectors[1]
            } else {
                g.line(&format!(
                    "v{} = bitcast.{shape} v{}",
                    vectors[2], vectors[1]
                ));
                vectors[2]
            };
            let address = g.place(16);
            g.store(value, address);
        }
        8 => {
            let (vector, flags) = (g.value_id(), g.flags());
            let address = g.place(16);
            g.line(&format!("v{vector} = load.i64x2 {flags}v{address}"));
            let lane = g.rng.below(2);
            g.emit(I64, &format!("vextract v{vector}, {lane}"));
        }
        9 => {
            // The call may keep no pointer, but it writes through this one.
            let (address, value) = (g.place(8), g.operand(I64));
            g.load(I64, address);
            g.emit(I64, &format!("call @touch(v{address}, v{value})"));
            g.load(I64, address);
        }
        10 => {
            // A pointer that goes through memory.
            let (cell, object) = (g.value_id(), g.object());
            g.line(&format!("v{cell} = stack_addr ss{SLOTS}"));
            let target = g.within(object, 8);
            g.store(target, cell);
            if g.rng.below(2) == 0 {
                let value = g.operand(I64);
                let address = g.place(8);
                g.store(value, address);
            }
            let loaded = g.value_id();
            let flags = g.flags();
            g.line(&format!("v{loaded} = load.ptr {flags}v{cell}"));
            if g.rng.below(2) == 0 {
                g.load(I64, loaded);
            } else {
                g.load(I64, target);
                let value = g.operand(I64);
                g.store(value, loaded);
                g.load(I64, target);
            }
        }
        11 => {
            let bytes = [4, 8, 16, 24][g.rng.below(4)];
            let (to, from) = (g.place(bytes), g.place(bytes));
            let length = g.emit(I64, &format!("iconst.i64 {bytes}"));
            if g.rng.below(2) == 0 {
                g.line(&format!("intrinsic memmove(v{to}, v{from}, v{length})"));
            } else {
                let byte = g.operand(0);
                g.line(&format!("intrinsic memset(v{to}, v{byte}, v{length})"));
            }
        }
        12 => {
            let slot = g.rng.below(SLOTS);
            let base = g.value_id();
            g.line(&format!("v{base} = stack_addr ss{slot}"));
            g.line(&format!("intrinsic lifetime_end(v{base})"));
            g.begin_slot(slot);
        }
        _ => return false,
    }
    true
}

fn generate(seed: u64) -> String {
    let mut g = Gen::new(seed);
    g.text.push_str(
        "func @touch(ptr, i64) -> i64 noinline local {
block0(v0: ptr, v1: i64):
    v2 = load.i64 align 1 v0
    store align 1 v1, v0
    return v2
}
func @fuzz(ptr, ptr, i64, i32) -> i64 {
",
    );
    for slot in 0..=SLOTS {
        writeln!(g.text, "    ss{slot} = stack_slot {BYTES}, align 8").unwrap();
    }
    g.text
        .push_str("block0(v0: ptr, v1: ptr, v2: i64, v3: i32):\n");
    let params = [(); 4].map(|()| g.value_id());
    g.pool
        .extend([(params[2], I64, false), (params[3], 2, false)]);
    for slot in 0..SLOTS {
        g.begin_slot(slot);
    }
    g.extra = Some(memory_operation);
    for _ in 0..2 + g.rng.below(5) {
        g.region(0);
    }
    let mut result = g.operand(I64);
    for slot in 0..SLOTS {
        if g.rng.below(3) == 0 {
            continue;
        }
        let base = g.value_id();
        g.line(&format!("v{base} = stack_addr ss{slot}"));
        for word in 0..BYTES / 8 {
            let address = g.offset(base, 8 * word);
            let value = g.load(I64, address);
            result = g.emit(I64, &format!("rotl v{result}, v{value}"));
            result = g.emit(I64, &format!("xor v{result}, v{value}"));
        }
        g.line(&format!("intrinsic lifetime_end(v{base})"));
    }
    g.line(&format!("return v{result}"));
    g.text.push_str("}\n");
    g.text
}

#[test]
fn random_memory_operations_keep_their_results() {
    let first = env("KEEL_FUZZ_SEED", 0);
    let iters = env("KEEL_FUZZ_ITERS", DEFAULT_ITERS);
    let mut schedules: Vec<Vec<&str>> = keel_opt::PASSES.iter().map(|p| vec![p.name()]).collect();
    schedules.push(MEMORY.to_vec());
    schedules.push(OptimizationTier::Full.pipeline().to_vec());
    let mut tally = Tally::default();
    let mut failures = Vec::new();
    for seed in first..first + iters {
        let src = generate(seed);
        let module = keel_ir::parse(&src).unwrap_or_else(|e| panic!("seed {seed}: {e}\n{src}"));
        if let Err(e) = keel_ir::verify_module(&module) {
            panic!("seed {seed}: {e:?}\n{src}");
        }
        for target in [VectorTarget::Aarch64Neon, VectorTarget::X86Sse2] {
            for schedule in &schedules {
                let mut after = module.clone();
                let result = keel_opt::run_passes_for_target(&mut after, schedule, target)
                    .map_err(|e| e.to_string())
                    .and_then(|()| compare(&module, &after, seed, &mut tally));
                if let Err(e) = result {
                    failures.push(format!("seed {seed}, {target:?}, {schedule:?}: {e}\n{src}"));
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} mismatch(es):\n{}",
        failures.len(),
        failures.first().unwrap()
    );
    assert!(tally.compared > 0, "{tally:?}");
}
