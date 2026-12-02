//! Dense string IDs backed by one text buffer and an open-addressed index.

#[derive(Clone, Debug, Default)]
pub struct StringTable<const MAX_START: usize = { usize::MAX }> {
    text: String,
    ends: Vec<usize>,
    // The low word is the ID plus one, or zero for an empty slot.
    slots: Vec<u64>,
}

impl<const MAX_START: usize> StringTable<MAX_START> {
    pub fn len(&self) -> usize {
        self.ends.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ends.is_empty()
    }

    /// The string assigned `id`, which must come from this table.
    pub fn name(&self, id: u32) -> &str {
        let id = id as usize;
        let start = if id == 0 { 0 } else { self.ends[id - 1] };
        &self.text[start..self.ends[id]]
    }

    pub fn get(&self, name: &str, hash: impl FnOnce(&str) -> u32) -> Option<u32> {
        if self.slots.is_empty() {
            return None;
        }
        (self.slots[self.find(name, hash(name))] as u32).checked_sub(1)
    }

    /// Returns the string's ID and whether it was added. Use the same hash
    /// function for lookups and insertions into a table.
    pub fn intern(&mut self, name: &str, hash: impl FnOnce(&str) -> u32) -> (u32, bool) {
        if self.ends.len() * 2 >= self.slots.len() {
            self.grow();
        }
        let hash = hash(name);
        let slot = self.find(name, hash);
        if let Some(id) = (self.slots[slot] as u32).checked_sub(1) {
            return (id, false);
        }
        assert!(self.text.len() <= MAX_START, "symbol names exceed 4 GiB");
        let index = u32::try_from(self.ends.len() + 1).expect("symbol table too large");
        self.text.push_str(name);
        self.ends.push(self.text.len());
        self.slots[slot] = u64::from(hash) << 32 | u64::from(index);
        (index - 1, true)
    }

    fn find(&self, name: &str, hash: u32) -> usize {
        let mask = self.slots.len() - 1;
        let mut index = hash as usize & mask;
        loop {
            let slot = self.slots[index];
            if slot == 0 || ((slot >> 32) as u32 == hash && self.name(slot as u32 - 1) == name) {
                return index;
            }
            index = (index + 1) & mask;
        }
    }

    fn grow(&mut self) {
        let size = (self.slots.len() * 2).max(64);
        let old = std::mem::replace(&mut self.slots, vec![0; size]);
        let mask = size - 1;
        for slot in old.into_iter().filter(|&slot| slot != 0) {
            let mut index = (slot >> 32) as usize & mask;
            while self.slots[index] != 0 {
                index = (index + 1) & mask;
            }
            self.slots[index] = slot;
        }
    }
}
