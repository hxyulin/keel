//! The assembler's Fx hash retains its original unrotated result.
use std::collections::{HashMap, HashSet};
use std::hash::BuildHasherDefault;

pub(crate) type FxHasher = keel_util::fxhash::FxHasher<0, false, false>;
pub(crate) type FxBuildHasher = BuildHasherDefault<FxHasher>;
pub(crate) type FxHashMap<K, V> = HashMap<K, V, FxBuildHasher>;
pub(crate) type FxHashSet<T> = HashSet<T, FxBuildHasher>;
