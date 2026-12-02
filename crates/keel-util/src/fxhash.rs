//! Fast, non-cryptographic hashes for compiler-internal lookup tables.
use std::hash::Hasher;

const SEED: u64 = 0x51_7c_c1_b7_27_22_0a_95;

#[derive(Clone, Copy, Default, Debug)]
/// Fx hash with compile-time choices for the byte tail, wide integers and
/// final rotation. Consumers keep the policies their hash tables use today.
pub struct FxHasher<
    const ROTATE: u32 = 26,
    const PAD_TAIL: bool = false,
    const SPLIT_U128: bool = true,
> {
    hash: u64,
}

impl<const ROTATE: u32, const PAD_TAIL: bool, const SPLIT_U128: bool>
    FxHasher<ROTATE, PAD_TAIL, SPLIT_U128>
{
    pub fn with_seed(hash: u64) -> Self {
        Self { hash }
    }

    #[inline]
    fn add(&mut self, word: u64) {
        self.hash = (self.hash.rotate_left(5) ^ word).wrapping_mul(SEED);
    }
}

impl<const ROTATE: u32, const PAD_TAIL: bool, const SPLIT_U128: bool> Hasher
    for FxHasher<ROTATE, PAD_TAIL, SPLIT_U128>
{
    #[inline]
    fn write(&mut self, mut bytes: &[u8]) {
        while let Some((chunk, rest)) = bytes.split_first_chunk::<8>() {
            self.add(u64::from_le_bytes(*chunk));
            bytes = rest;
        }
        if PAD_TAIL {
            if !bytes.is_empty() {
                let mut word = [0; 8];
                word[..bytes.len()].copy_from_slice(bytes);
                self.add(u64::from_le_bytes(word));
            }
            return;
        }
        if let Some((chunk, rest)) = bytes.split_first_chunk::<4>() {
            self.add(u32::from_le_bytes(*chunk) as u64);
            bytes = rest;
        }
        for &b in bytes {
            self.add(b as u64);
        }
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.add(i as u64);
    }

    #[inline]
    fn write_u16(&mut self, i: u16) {
        if PAD_TAIL {
            self.write(&i.to_ne_bytes());
        } else {
            self.add(i as u64);
        }
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        if PAD_TAIL {
            self.write(&i.to_ne_bytes());
        } else {
            self.add(i as u64);
        }
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        if PAD_TAIL {
            self.write(&i.to_ne_bytes());
        } else {
            self.add(i);
        }
    }

    #[inline]
    fn write_u128(&mut self, i: u128) {
        if SPLIT_U128 {
            self.add(i as u64);
            self.add((i >> 64) as u64);
        } else {
            self.write(&i.to_ne_bytes());
        }
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add(i as u64);
    }

    /// Rotated as in rustc-hash 2: the multiply mixes into the high bits,
    /// while hash tables pick buckets with the low ones. Unrotated, keys
    /// differing only above their low bits (aligned addresses, short
    /// strings) crowd the same buckets.
    #[inline]
    fn finish(&self) -> u64 {
        self.hash.rotate_left(ROTATE)
    }
}
