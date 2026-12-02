//! A fast, non-cryptographic hasher for compiler-internal maps.
//!
//! This is the Firefox/rustc "Fx" hash: one rotate, xor and multiply per word.
//! It is not resistant to adversarial keys, which is fine for maps keyed by
//! entities, interned symbols and IR data. The standard `RandomState`
//! (SipHash-1-3) costs several times more per key and showed up as 4-5% of
//! optimized compile time. Hash order is fixed rather than randomized, so code
//! must still not depend on map iteration order for its output.

use std::collections::{HashMap, HashSet};
use std::hash::BuildHasherDefault;

pub type FxHasher = keel_util::fxhash::FxHasher<26>;
pub type FxBuildHasher = BuildHasherDefault<FxHasher>;
pub type FxHashMap<K, V> = HashMap<K, V, FxBuildHasher>;
pub type FxHashSet<T> = HashSet<T, FxBuildHasher>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_round_trip() {
        let mut m: FxHashMap<u32, &str> = FxHashMap::default();
        for i in 0..1000 {
            m.insert(i, "x");
        }
        assert_eq!(m.len(), 1000);
        assert!((0..1000).all(|i| m.contains_key(&i)));
        let s: FxHashSet<&str> = ["a", "bb", "ccccccccc"].into_iter().collect();
        assert!(s.contains("ccccccccc") && !s.contains("c"));
    }
}
