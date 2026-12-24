//! Fx hashing for linker maps with the final partial word zero padded.
use std::hash::BuildHasherDefault;

pub(crate) type FxHasher = keel_util::fxhash::FxHasher<26, true, false>;

pub(crate) type Map<K, V> = std::collections::HashMap<K, V, BuildHasherDefault<FxHasher>>;
pub(crate) type Set<K> = std::collections::HashSet<K, BuildHasherDefault<FxHasher>>;
