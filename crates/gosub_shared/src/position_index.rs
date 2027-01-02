//! A hashed index into a list of named items, for lists that are short almost always and
//! long now and then.
//!
//! The index holds positions, not names: each lookup hashes the name it is given and compares
//! it against the item at a stored position, so the names live only in the list. Each entry
//! keeps its hash too, so growing the table does not hash every name again. The caller keeps
//! the list and tells the index about every change to it.
//!
//! The name can be any hashable key (`str`, `[u8]`), but one index must be given the same key
//! type in every call: a `str` and its bytes hash differently, so a mixed lookup misses.

use crate::memory::{HeapSize, Walk};
use hashbrown::hash_table::Entry;
use hashbrown::HashTable;
use std::hash::{BuildHasher, Hash, RandomState};

/// Above this many items a list keeps an index. Below it a scan is cheaper than a hash, and
/// the index would cost more than the list.
pub const INDEX_FROM: usize = 16;

#[derive(Clone, Copy, Debug)]
struct Slot {
    pos: usize,
    hash: u64,
}

#[derive(Clone, Debug)]
pub struct PositionIndex {
    table: HashTable<Slot>,
    /// Seeded per index, like the std maps, since the names come from the page.
    state: RandomState,
}

impl PositionIndex {
    /// Indexes every item of `items`, which must have distinct names.
    pub fn new<T, K: Hash + Eq + ?Sized>(items: &[T], name: impl Fn(&T) -> &K) -> Self {
        let mut index = Self {
            table: HashTable::with_capacity(items.len()),
            state: RandomState::new(),
        };
        for pos in 0..items.len() {
            index.insert(items, pos, &name);
        }
        index
    }

    /// The number of indexed items. Matches the list's length as long as the caller reports
    /// every change.
    pub fn len(&self) -> usize {
        self.table.len()
    }

    pub fn is_empty(&self) -> bool {
        self.table.is_empty()
    }

    fn hash<K: Hash + ?Sized>(&self, name: &K) -> u64 {
        self.state.hash_one(name)
    }

    /// The position of the item called `name`.
    pub fn find<T, K: Hash + Eq + ?Sized>(&self, items: &[T], name: &K, name_of: impl Fn(&T) -> &K) -> Option<usize> {
        let hash = self.hash(name);
        self.table
            .find(hash, |slot| slot.hash == hash && name_of(&items[slot.pos]) == name)
            .map(|slot| slot.pos)
    }

    /// Adds the item at `pos`, which is already in `items` and not yet indexed.
    pub fn insert<T, K: Hash + ?Sized>(&mut self, items: &[T], pos: usize, name_of: impl Fn(&T) -> &K) {
        let hash = self.hash(name_of(&items[pos]));
        self.table.insert_unique(hash, Slot { pos, hash }, |slot| slot.hash);
    }

    /// The position of the item called `name`; when there is none, indexes `name` at
    /// `items.len()` for the item the caller pushes next. One hash and one probe for both.
    pub fn find_or_reserve<T, K: Hash + Eq + ?Sized>(
        &mut self,
        items: &[T],
        name: &K,
        name_of: impl Fn(&T) -> &K,
    ) -> Option<usize> {
        let hash = self.hash(name);
        let entry = self.table.entry(
            hash,
            |slot| slot.hash == hash && name_of(&items[slot.pos]) == name,
            |slot| slot.hash,
        );
        match entry {
            Entry::Occupied(entry) => Some(entry.get().pos),
            Entry::Vacant(entry) => {
                entry.insert(Slot { pos: items.len(), hash });
                None
            }
        }
    }

    /// Drops the entry for the item at `pos`, called `name`, without moving the others. For
    /// an item that is renamed in place.
    pub fn forget<K: Hash + ?Sized>(&mut self, name: &K, pos: usize) {
        if let Ok(entry) = self.table.find_entry(self.hash(name), |slot| slot.pos == pos) {
            entry.remove();
        }
    }

    /// Drops the entry for the item at `pos`, called `name`, that is removed from the list,
    /// and moves the positions after it down by one.
    pub fn remove<K: Hash + ?Sized>(&mut self, name: &K, pos: usize) {
        self.forget(name, pos);
        for slot in self.table.iter_mut() {
            if slot.pos > pos {
                slot.pos -= 1;
            }
        }
    }
}

impl HeapSize for PositionIndex {
    fn heap_size(&self, walk: &mut Walk) {
        walk.bytes(self.table.allocation_size());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(s: &String) -> &str {
        s
    }

    #[test]
    fn follows_removals_and_renames() {
        let mut items: Vec<String> = (0..40).map(|i| format!("n{i}")).collect();
        let mut index = PositionIndex::new(&items, name);
        assert_eq!(index.find(&items, "n17", name), Some(17));
        assert_eq!(index.find(&items, "x", name), None);

        let gone = items.remove(5);
        index.remove(&gone, 5);
        assert_eq!(index.find(&items, "n5", name), None);
        assert_eq!(index.find(&items, "n6", name), Some(5));
        assert_eq!(index.find(&items, "n39", name), Some(38));

        index.forget("n0", 0);
        items[0] = "renamed".into();
        index.insert(&items, 0, name);
        assert_eq!(index.find(&items, "renamed", name), Some(0));
        assert_eq!(index.find(&items, "n0", name), None);

        assert_eq!(index.find_or_reserve(&items, "n9", name), Some(8));
        assert_eq!(index.find_or_reserve(&items, "last", name), None);
        items.push("last".into());
        assert_eq!(index.find(&items, "last", name), Some(39));
        for (pos, item) in items.iter().enumerate() {
            assert_eq!(index.find(&items, item.as_str(), name), Some(pos));
        }
    }
}
