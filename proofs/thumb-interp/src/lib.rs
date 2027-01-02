//! Standalone Kani formal equivalence proofs for Keel's ARMv7E-M and FPv5-D16
//! Thumb-2 interpreter (`keel-disasm` + `keel-thumb-interp`).
//!
//! Each harness verifies Keel's decoding and execution semantics against an
//! independent specification transcribed from Arm DDI 0403E.e (ARMv7-M
//! Architecture Reference Manual).
#![cfg(kani)]
#![forbid(unsafe_code)]

mod dsp_saturating;
mod fp_v5;
mod parallel_simd;
mod shift_it;

use keel_disasm::thumb::{Operation, decode};
use keel_thumb_interp::Flags;

pub(crate) fn any_flags() -> Flags {
    Flags {
        n: kani::any(),
        z: kani::any(),
        c: kani::any(),
        v: kani::any(),
    }
}

pub(crate) fn decode16(hw: u16) -> Operation {
    let bytes = hw.to_le_bytes();
    let inst = decode(&bytes, 0).expect("valid 16-bit Thumb instruction");
    assert_eq!(inst.len(), 2);
    inst.operation().expect("supported 16-bit Thumb operation")
}

pub(crate) fn decode32(hw1: u16, hw2: u16) -> Operation {
    let [a, b] = hw1.to_le_bytes();
    let [c, d] = hw2.to_le_bytes();
    let inst = decode(&[a, b, c, d], 0).expect("valid 32-bit Thumb-2 instruction");
    assert_eq!(inst.len(), 4);
    inst.operation()
        .expect("supported 32-bit Thumb-2 operation")
}
