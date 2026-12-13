//! Stable global identities with definitions iterated in name order.

use super::Target;
use crate::Result;
use keel_util::fxhash::FxHasher;
use std::borrow::Cow;
use std::collections::{HashMap, hash_map::Entry};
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

enum Name<'a> {
    Input(&'a str),
    Owned(Arc<str>),
}

impl Name<'_> {
    fn as_str(&self) -> &str {
        match self {
            Self::Input(name) => name,
            Self::Owned(name) => name,
        }
    }
}

/// Names map to identities through a hash table. Iteration needs byte
/// order, for the symbol table and the export trie; the order is sorted on
/// first use and kept until a new name is interned.
#[derive(Default)]
pub(crate) struct Globals<'a> {
    // Separate tables keep both key types at two words. A spelling occurs
    // only in the first table that interned it.
    input_ids: HashMap<&'a str, GlobalId, BuildHasherDefault<FxHasher>>,
    owned_ids: HashMap<Arc<str>, GlobalId, BuildHasherDefault<FxHasher>>,
    names: Vec<Name<'a>>,
    targets: Vec<Option<Target>>,
    order: OnceLock<Vec<GlobalId>>,
}
impl<'a> Globals<'a> {
    pub(crate) fn reserve_definitions(&mut self, count: usize) {
        // Bound the initial estimate and leave room for imports.
        let count = count.min(512 * 1024);
        let capacity = count + count / 8;
        self.input_ids.reserve(capacity);
        self.names.reserve_exact(capacity);
        self.targets.reserve_exact(capacity);
    }

    #[expect(
        clippy::ptr_arg,
        reason = "the Cow variant supplies the input lifetime"
    )]
    pub(crate) fn intern_input(&mut self, name: &Cow<'a, str>) -> Result<GlobalId> {
        if let Cow::Borrowed(name) = name {
            if let Some(&id) = self.owned_ids.get(*name) {
                return Ok(id);
            }
            return match self.input_ids.entry(*name) {
                Entry::Occupied(entry) => Ok(*entry.get()),
                Entry::Vacant(entry) => {
                    let id = Self::append(
                        Name::Input(name),
                        &mut self.names,
                        &mut self.targets,
                        &mut self.order,
                    )?;
                    Ok(*entry.insert(id))
                }
            };
        }
        self.intern(name)
    }

    pub(crate) fn intern(&mut self, name: &str) -> Result<GlobalId> {
        if let Some(id) = self.id(name) {
            return Ok(id);
        }
        let name: Arc<str> = name.into();
        let id = Self::append(
            Name::Owned(name.clone()),
            &mut self.names,
            &mut self.targets,
            &mut self.order,
        )?;
        self.owned_ids.insert(name, id);
        Ok(id)
    }

    fn append(
        name: Name<'a>,
        names: &mut Vec<Name<'a>>,
        targets: &mut Vec<Option<Target>>,
        order: &mut OnceLock<Vec<GlobalId>>,
    ) -> Result<GlobalId> {
        let value = u32::try_from(targets.len())
            .ok()
            .and_then(|n| n.checked_add(1))
            .and_then(NonZeroU32::new)
            .ok_or("global symbol table exceeds 32-bit IDs")?;
        targets.push(None);
        names.push(name);
        *order = OnceLock::new();
        Ok(GlobalId(value))
    }
    pub(crate) fn id(&self, name: &str) -> Option<GlobalId> {
        self.input_ids
            .get(name)
            .or_else(|| self.owned_ids.get(name))
            .copied()
    }
    pub(crate) fn target(&self, id: GlobalId) -> Option<Target> {
        self.targets[id.index()]
    }
    pub(crate) fn set(&mut self, id: GlobalId, target: Target) {
        self.targets[id.index()] = Some(target);
    }
    pub(crate) fn insert(&mut self, name: Cow<'a, str>, target: Target) -> Result<()> {
        let id = self.intern_input(&name)?;
        self.set(id, target);
        Ok(())
    }
    pub(crate) fn get(&self, name: &str) -> Option<&Target> {
        let id = self.id(name)?;
        self.targets[id.index()].as_ref()
    }
    pub(crate) fn contains_key(&self, name: &str) -> bool {
        self.get(name).is_some()
    }
    pub(crate) fn id_count(&self) -> usize {
        self.targets.len()
    }
    pub(crate) fn targets(&self) -> impl Iterator<Item = Option<Target>> + '_ {
        self.targets.iter().copied()
    }

    /// External symbol table order. Standalone images put main first and
    /// use global IDs for the remaining symbols.
    pub(crate) fn definitions(
        &self,
        standalone: bool,
    ) -> impl Iterator<Item = (usize, &str, &Target)> + '_ {
        let first = standalone
            .then(|| self.id("_main").map(GlobalId::index))
            .flatten();
        let order = (!standalone).then(|| self.order());
        first
            .into_iter()
            .chain((0..self.targets.len()).filter_map(move |index| {
                let index = order.map_or(index, |order| order[index].index());
                (Some(index) != first).then_some(index)
            }))
            .filter_map(|index| {
                Some((
                    index,
                    self.names[index].as_str(),
                    self.targets[index].as_ref()?,
                ))
            })
    }

    // Clearing a definition keeps its identity valid for existing source IDs.
    pub(crate) fn retain(&mut self, mut keep: impl FnMut(&str, &mut Target) -> bool) {
        for (index, target) in self.targets.iter_mut().enumerate() {
            if target
                .as_mut()
                .is_some_and(|t| !keep(self.names[index].as_str(), t))
            {
                *target = None;
            }
        }
    }
    fn order(&self) -> &[GlobalId] {
        self.order.get_or_init(|| {
            // IDs are dense. Preserve input order before sorting so ordered
            // symbol tables take the sort's linear path.
            let mut order: Vec<_> = (1..=self.targets.len() as u32)
                .map(|id| GlobalId(NonZeroU32::new(id).unwrap()))
                .collect();
            order.sort_unstable_by_key(|id| self.names[id.index()].as_str());
            order
        })
    }
}
pub(crate) struct Definitions<'a, 'input> {
    order: std::slice::Iter<'a, GlobalId>,
    globals: &'a Globals<'input>,
}
impl<'a> Iterator for Definitions<'a, '_> {
    type Item = (&'a str, &'a Target);
    fn next(&mut self) -> Option<Self::Item> {
        for id in self.order.by_ref() {
            if let Some(target) = &self.globals.targets[id.index()] {
                return Some((self.globals.names[id.index()].as_str(), target));
            }
        }
        None
    }
}
impl<'a, 'input> IntoIterator for &'a Globals<'input> {
    type Item = (&'a str, &'a Target);
    type IntoIter = Definitions<'a, 'input>;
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
    fn borrowed_and_owned_names_share_identities() {
        let mut globals = Globals::default();
        let first = globals.intern_input(&Cow::Borrowed("_z")).unwrap();
        assert_eq!(first, globals.intern("_z").unwrap());
        let second = globals.intern("_a").unwrap();
        assert_eq!(second, globals.intern_input(&Cow::Borrowed("_a")).unwrap());
        globals.set(first, Target::Definition(0, 1));
        globals.set(second, Target::Definition(0, 2));
        assert_eq!(
            (&globals)
                .into_iter()
                .map(|(name, _)| name)
                .collect::<Vec<_>>(),
            ["_a", "_z"]
        );
    }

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
