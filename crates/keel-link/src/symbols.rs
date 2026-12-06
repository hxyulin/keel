//! Stable global identities with definitions iterated in name order.

use crate::{Result, Target};
use keel_util::fxhash::FxHasher;
use std::collections::HashMap;
use std::hash::BuildHasherDefault;
use std::num::NonZeroU32;
use std::sync::{Arc, OnceLock};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct GlobalId(NonZeroU32);
impl GlobalId {
    pub(crate) fn index(self) -> usize {
        self.0.get() as usize - 1
    }
}

/// Names map to identities through a hash table. Iteration needs byte
/// order, for the symbol table and the export trie; the order is sorted on
/// first use and kept until a new name is interned.
#[derive(Default)]
pub(crate) struct Globals {
    ids: HashMap<Arc<str>, GlobalId, BuildHasherDefault<FxHasher>>,
    names: Vec<Arc<str>>,
    targets: Vec<Option<Target>>,
    order: OnceLock<Vec<GlobalId>>,
}
impl Globals {
    pub(crate) fn intern(&mut self, name: &str) -> Result<GlobalId> {
        if let Some(&id) = self.ids.get(name) {
            return Ok(id);
        }
        let value = u32::try_from(self.targets.len())
            .ok()
            .and_then(|n| n.checked_add(1))
            .and_then(NonZeroU32::new)
            .ok_or("global symbol table exceeds 32-bit IDs")?;
        let id = GlobalId(value);
        let name: Arc<str> = name.into();
        self.targets.push(None);
        self.names.push(name.clone());
        self.ids.insert(name, id);
        self.order = OnceLock::new();
        Ok(id)
    }
    pub(crate) fn id(&self, name: &str) -> Option<GlobalId> {
        self.ids.get(name).copied()
    }
    pub(crate) fn target(&self, id: GlobalId) -> Option<Target> {
        self.targets[id.index()]
    }
    pub(crate) fn set(&mut self, id: GlobalId, target: Target) {
        self.targets[id.index()] = Some(target);
    }
    pub(crate) fn insert(&mut self, name: String, target: Target) -> Result<()> {
        let id = self.intern(&name)?;
        self.set(id, target);
        Ok(())
    }
    pub(crate) fn get(&self, name: &str) -> Option<&Target> {
        let id = self.ids.get(name)?;
        self.targets[id.index()].as_ref()
    }
    pub(crate) fn contains_key(&self, name: &str) -> bool {
        self.get(name).is_some()
    }
    pub(crate) fn id_count(&self) -> usize {
        self.targets.len()
    }
    // Clearing a definition keeps its identity valid for existing source IDs.
    pub(crate) fn retain(&mut self, mut keep: impl FnMut(&str, &mut Target) -> bool) {
        for (name, target) in self.names.iter().zip(&mut self.targets) {
            if target.as_mut().is_some_and(|t| !keep(name, t)) {
                *target = None;
            }
        }
    }
    fn order(&self) -> &[GlobalId] {
        self.order.get_or_init(|| {
            let mut order: Vec<GlobalId> = self.ids.values().copied().collect();
            order.sort_unstable_by(|a, b| self.names[a.index()].cmp(&self.names[b.index()]));
            order
        })
    }
}
pub(crate) struct Definitions<'a> {
    order: std::slice::Iter<'a, GlobalId>,
    globals: &'a Globals,
}
impl<'a> Iterator for Definitions<'a> {
    type Item = (&'a str, &'a Target);
    fn next(&mut self) -> Option<Self::Item> {
        for id in self.order.by_ref() {
            if let Some(target) = &self.globals.targets[id.index()] {
                return Some((&self.globals.names[id.index()], target));
            }
        }
        None
    }
}
impl<'a> IntoIterator for &'a Globals {
    type Item = (&'a str, &'a Target);
    type IntoIter = Definitions<'a>;
    fn into_iter(self) -> Self::IntoIter {
        Definitions {
            order: self.order().iter(),
            globals: self,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn identities_survive_pruning_and_definitions_keep_name_order() {
        let mut globals = Globals::default();
        let z = globals.intern("z").unwrap();
        let a = globals.intern("a").unwrap();
        let unused = globals.intern("unused").unwrap();
        assert_eq!(globals.intern("z").unwrap(), z);
        assert!(globals.get("unused").is_none());
        globals.set(z, Target::Definition(2, 7));
        globals.set(a, Target::Common(8));
        assert_eq!(
            (&globals).into_iter().map(|(s, _)| s).collect::<Vec<_>>(),
            ["a", "z"]
        );
        globals.retain(|name, _| name != "a");
        assert!(globals.target(a).is_none());
        assert_eq!(globals.intern("a").unwrap(), a);
        globals.set(a, Target::Import(3));
        assert!(matches!(globals.target(a), Some(Target::Import(3))));
        assert!(matches!(globals.target(z), Some(Target::Definition(2, 7))));
        assert!(globals.target(unused).is_none());
        assert_eq!(
            (&globals).into_iter().map(|(s, _)| s).collect::<Vec<_>>(),
            ["a", "z"]
        );
    }
}
