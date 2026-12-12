//! Stable global identities with definitions iterated in name order.

use crate::{Result, Target};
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

enum Names<'a> {
    Owned(Vec<Arc<str>>),
    Mixed(Vec<Name<'a>>),
}

impl Default for Names<'_> {
    fn default() -> Self {
        Self::Owned(Vec::new())
    }
}

impl<'a> Names<'a> {
    fn push(&mut self, name: Name<'a>) {
        match self {
            Self::Owned(names) => {
                let Name::Owned(name) = name else {
                    unreachable!("owned symbol table cannot borrow an input name")
                };
                names.push(name);
            }
            Self::Mixed(names) => names.push(name),
        }
    }

    fn get(&self, id: usize) -> &str {
        match self {
            Self::Owned(names) => &names[id],
            Self::Mixed(names) => names[id].as_str(),
        }
    }
}

/// Names map to identities through a hash table. Iteration needs byte
/// order, for the symbol table and the export trie; the order is sorted on
/// first use and kept until a new name is interned.
#[derive(Default)]
pub(crate) struct Globals<'a> {
    input_ids: HashMap<&'a str, GlobalId, BuildHasherDefault<FxHasher>>,
    ids: HashMap<Arc<str>, GlobalId, BuildHasherDefault<FxHasher>>,
    names: Names<'a>,
    targets: Vec<Option<Target>>,
    order: OnceLock<Vec<GlobalId>>,
}
impl<'a> Globals<'a> {
    pub(crate) fn new(borrow_input: bool) -> Self {
        Self {
            names: if borrow_input {
                Names::Mixed(Vec::new())
            } else {
                Names::default()
            },
            ..Self::default()
        }
    }

    pub(crate) fn borrows_inputs(&self) -> bool {
        matches!(self.names, Names::Mixed(_))
    }

    pub(crate) fn reserve_definitions(&mut self, count: usize) {
        // Definition rows can include many copies of the same weak symbol.
        // Bound the initial estimate and leave room for imports.
        let count = count.min(512 * 1024);
        let capacity = count + count / 8;
        if let Names::Mixed(names) = &mut self.names {
            self.input_ids.reserve(capacity);
            names.reserve_exact(capacity);
            self.targets.reserve_exact(capacity);
        }
    }

    #[expect(
        clippy::ptr_arg,
        reason = "the Cow variant supplies the input lifetime"
    )]
    pub(crate) fn intern_input(&mut self, name: &Cow<'a, str>) -> Result<GlobalId> {
        if self.borrows_inputs()
            && let Cow::Borrowed(name) = name
        {
            if let Some(&id) = self.ids.get(*name) {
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
        self.ids.insert(name, id);
        Ok(id)
    }

    fn append(
        name: Name<'a>,
        names: &mut Names<'a>,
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
        if self.borrows_inputs()
            && let Some(&id) = self.input_ids.get(name)
        {
            return Some(id);
        }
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
            .filter_map(|index| Some((index, self.names.get(index), self.targets[index].as_ref()?)))
    }

    // Clearing a definition keeps its identity valid for existing source IDs.
    pub(crate) fn retain(&mut self, mut keep: impl FnMut(&str, &mut Target) -> bool) {
        for (index, target) in self.targets.iter_mut().enumerate() {
            if target
                .as_mut()
                .is_some_and(|t| !keep(self.names.get(index), t))
            {
                *target = None;
            }
        }
    }
    fn order(&self) -> &[GlobalId] {
        self.order.get_or_init(|| {
            let mut order: Vec<GlobalId> = self.ids.values().copied().collect();
            match &self.names {
                Names::Owned(names) => {
                    order.sort_unstable_by(|a, b| names[a.index()].cmp(&names[b.index()]))
                }
                Names::Mixed(names) => {
                    order.reserve(self.input_ids.len());
                    order.extend(self.input_ids.values());
                    order.sort_unstable_by(|a, b| {
                        names[a.index()].as_str().cmp(names[b.index()].as_str())
                    });
                }
            }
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
                return Some((self.globals.names.get(id.index()), target));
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
        let mut globals = Globals::new(true);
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
