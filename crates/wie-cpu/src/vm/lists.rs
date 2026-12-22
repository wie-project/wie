//! Short lists of cache words by guest address: the maps of a code cache.
//!
//! A large program has about a million of these lists, and nearly every one is
//! of one or two words. So those are all an entry of the table has room for, and
//! the rest of a longer list is elsewhere.

use foldhash::{HashMap, HashMapExt};
use smallvec::SmallVec;

/// No word of a cache.
const NONE: u32 = u32::MAX;

/// Bytes the table of `map` takes: a power of two of slots, of which it fills
/// seven eighths, with a byte of its own for each.
pub(super) fn table_bytes<K, V>(map: &HashMap<K, V>) -> usize {
    let slots = match map.capacity() {
        0 => 0,
        fits => (fits * 8 / 7).next_power_of_two(),
    };
    slots * (size_of::<(K, V)>() + 1)
}

pub(super) struct Lists {
    /// The last two words of each list, [`NONE`] behind a single one.
    last: HashMap<u64, [u32; 2]>,
    /// The words before those, oldest first, of the lists that have more.
    before: HashMap<u64, Vec<u32>>,
}

impl Lists {
    pub(super) fn new() -> Self {
        Self {
            last: HashMap::new(),
            before: HashMap::new(),
        }
    }

    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.last.is_empty()
    }

    /// Heap bytes, near enough.
    pub(super) fn bytes(&self) -> usize {
        let words: usize = self.before.values().map(Vec::capacity).sum();
        table_bytes(&self.last) + table_bytes(&self.before) + words * size_of::<u32>()
    }

    pub(super) fn push(&mut self, key: u64, word: usize) {
        let word = word as u32;
        debug_assert_ne!(word, NONE);
        let last = self.last.entry(key).or_insert([NONE; 2]);
        match last {
            [NONE, _] => last[0] = word,
            [_, NONE] => last[1] = word,
            [first, second] => {
                self.before.entry(key).or_default().push(*first);
                *last = [*second, word];
            }
        }
    }

    /// The words of the list of `key`, the last one first.
    pub(super) fn newest_first(&self, key: u64) -> impl Iterator<Item = usize> + '_ {
        let [first, second] = self.last.get(&key).copied().unwrap_or([NONE; 2]);
        let last = [second, first].into_iter().filter(|&word| word != NONE);
        // Looked up only by who comes that far.
        let before = std::iter::once(())
            .filter(move |()| second != NONE)
            .filter_map(move |()| self.before.get(&key))
            .flat_map(|words| words.iter().rev().copied());
        last.chain(before).map(|word| word as usize)
    }

    /// Take the list of `key` out.
    pub(super) fn remove(&mut self, key: u64) -> SmallVec<[usize; 4]> {
        let list = self.newest_first(key).collect();
        self.forget(key);
        list
    }

    /// Keep the words of `key` that `keep` holds for. Whether none is left of a
    /// list that there was.
    pub(super) fn retain(&mut self, key: u64, mut keep: impl FnMut(usize) -> bool) -> bool {
        if !self.last.contains_key(&key) {
            return false;
        }
        let list = self.remove(key);
        let mut empty = true;
        for word in list.into_iter().rev().filter(|&word| keep(word)) {
            self.push(key, word);
            empty = false;
        }
        empty
    }

    fn forget(&mut self, key: u64) {
        if self
            .last
            .remove(&key)
            .is_some_and(|[_, second]| second != NONE)
        {
            let _words = self.before.remove(&key);
        }
    }

    #[cfg(test)]
    pub(super) fn keys(&self) -> impl Iterator<Item = u64> + '_ {
        self.last.keys().copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(lists: &Lists, key: u64) -> Vec<usize> {
        lists.newest_first(key).collect()
    }

    /// Against a plain vector per key, for lists of every length up to six.
    #[test]
    fn a_list_keeps_its_order_whatever_leaves_it() {
        for len in 0..=6_usize {
            for kept in 0..1_usize << len {
                let mut lists = Lists::new();
                lists.push(7, 1000);
                for word in 0..len {
                    lists.push(5, word);
                }
                let all: Vec<usize> = (0..len).rev().collect();
                assert_eq!(list(&lists, 5), all);
                let empty = lists.retain(5, |word| kept >> word & 1 == 1);
                let mut left: Vec<usize> = all
                    .into_iter()
                    .filter(|word| kept >> word & 1 == 1)
                    .collect();
                assert_eq!(empty, len != 0 && left.is_empty());
                assert_eq!(list(&lists, 5), left);
                lists.push(5, 99);
                left.insert(0, 99);
                assert_eq!(lists.remove(5).to_vec(), left);
                assert_eq!(list(&lists, 5), [0; 0]);
                assert_eq!(list(&lists, 7), [1000], "the others stay");
                assert!(!lists.retain(7, |_| true));
                assert!(lists.retain(7, |_| false));
                assert!(lists.is_empty() && lists.before.is_empty());
            }
        }
    }
}
