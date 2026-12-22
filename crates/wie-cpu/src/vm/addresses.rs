//! Which guest addresses a vCPU has translated, and where.
//!
//! Every instruction of a unit has an entry, because the guest may come back in
//! at any of them. Placing or dropping a unit therefore touches about a hundred
//! entries, nearly all of them neighbours, so they are kept in chunks of
//! [`BYTES`] guest bytes: one hash per chunk and not one per instruction.

use std::cell::Cell;

use foldhash::{HashMap, HashMapExt};

/// Guest bytes one chunk covers: a bit of a `u64` each.
const BYTES: usize = 64;

/// The chunk `ip` is in, and its place there.
fn split(ip: u64) -> (u64, usize) {
    (ip / BYTES as u64, (ip % BYTES as u64) as usize)
}

#[derive(Default)]
struct Chunk {
    /// Addresses that have a translation.
    live: u64,
    /// Addresses a stub or an unlinked trampoline may be waiting for.
    awaited: u64,
    /// First cache word of each live address, in address order. An instruction
    /// is four bytes on average, so most of a chunk's addresses never have one.
    words: Vec<u32>,
}

/// The places whose bit is set, lowest first.
fn bits(mut set: u64) -> impl Iterator<Item = usize> {
    std::iter::from_fn(move || {
        let at = set.trailing_zeros() as usize;
        set &= set.wrapping_sub(1);
        (at < BYTES).then_some(at)
    })
}

impl Chunk {
    fn word(&self, at: usize) -> Option<usize> {
        let below = self.live & ((1 << at) - 1);
        (self.live >> at & 1 == 1).then(|| self.words[below.count_ones() as usize] as usize)
    }

    /// Record the translations of the addresses in `new`, over the ones they
    /// had: `words` has the first word of each at its place. Returns those that
    /// something waited for, which is then forgotten.
    fn place(&mut self, new: u64, words: &mut [u32; BYTES]) -> u64 {
        for (at, &word) in bits(self.live).zip(&self.words) {
            if new >> at & 1 == 0 {
                words[at] = word;
            }
        }
        self.live |= new;
        let count = self.live.count_ones() as usize;
        self.words.clear();
        self.words.reserve_exact(count);
        self.words.extend(bits(self.live).map(|at| words[at]));
        let woken = self.awaited & new;
        self.awaited &= !new;
        woken
    }

    /// Forget the addresses of `of` whose words are in `gone`, and return them.
    fn remove(&mut self, of: u64, gone: &std::ops::Range<usize>) -> u64 {
        let mut removed = 0;
        let mut kept = 0;
        for (index, at) in bits(self.live).enumerate() {
            let word = self.words[index];
            if of >> at & 1 == 1 && gone.contains(&(word as usize)) {
                removed |= 1 << at;
            } else {
                self.words[kept] = word;
                kept += 1;
            }
        }
        self.words.truncate(kept);
        self.live &= !removed;
        removed
    }
}

/// What became of one address of a unit that is dropped.
pub(super) enum Dropped {
    /// It has no translation any more.
    Gone,
    /// A later unit had translated it again, and that translation stays.
    Moved,
}

#[derive(Default)]
pub(super) struct Addresses {
    chunks: HashMap<u64, Chunk>,
}

impl Addresses {
    pub(super) fn footprint(&self) -> usize {
        let words: usize = self.chunks.values().map(|c| c.words.capacity()).sum();
        self.chunks.capacity() * size_of::<(u64, Chunk)>() + words * size_of::<u32>()
    }

    /// First cache word of the translation of `ip`.
    pub(super) fn word(&self, ip: u64) -> Option<usize> {
        let (chunk, at) = split(ip);
        self.chunks.get(&chunk)?.word(at)
    }

    /// Whether an address is translated, for a caller that asks about one
    /// neighbour after the other.
    pub(super) fn probe(&self) -> impl Fn(u64) -> bool + '_ {
        let last = Cell::new((u64::MAX, 0));
        move |ip| {
            let (chunk, at) = split(ip);
            if last.get().0 != chunk {
                last.set((chunk, self.chunks.get(&chunk).map_or(0, |c| c.live)));
            }
            last.get().1 >> at & 1 == 1
        }
    }

    /// Record the translation of each of `unit`: guest address, first word.
    /// Tells `woken` about the ones that something waited for.
    pub(super) fn place(
        &mut self,
        unit: impl Iterator<Item = (u64, usize)>,
        mut woken: impl FnMut(u64, usize),
    ) {
        let mut unit = unit.peekable();
        let mut words = [0; BYTES];
        while let Some(&(first, _)) = unit.peek() {
            let key = split(first).0;
            let mut new = 0_u64;
            while let Some((ip, word)) = unit.next_if(|&(ip, _)| split(ip).0 == key) {
                let at = split(ip).1;
                new |= 1 << at;
                words[at] = word as u32;
            }
            let waited = self.chunks.entry(key).or_default().place(new, &mut words);
            for at in bits(waited) {
                woken(key * BYTES as u64 + at as u64, words[at] as usize);
            }
        }
    }

    /// Take the translations of `ips` that start in `words` away, and tell
    /// `each` about every one of `ips` that has or had one.
    pub(super) fn drop_unit(
        &mut self,
        ips: impl Iterator<Item = u64>,
        words: std::ops::Range<usize>,
        mut each: impl FnMut(u64, Dropped),
    ) {
        let mut ips = ips.peekable();
        while let Some(&first) = ips.peek() {
            let key = split(first).0;
            let mut unit = 0_u64;
            while let Some(ip) = ips.next_if(|&ip| split(ip).0 == key) {
                unit |= 1 << split(ip).1;
            }
            let Some(chunk) = self.chunks.get_mut(&key) else {
                continue;
            };
            let had = chunk.live & unit;
            let gone = chunk.remove(unit, &words);
            for at in bits(had) {
                let what = if gone >> at & 1 == 1 {
                    Dropped::Gone
                } else {
                    Dropped::Moved
                };
                each(key * BYTES as u64 + at as u64, what);
            }
            self.free_if_empty(key);
        }
    }

    /// Something waits for `ip` to be translated: the next [`Self::place`]
    /// of it finds that out.
    pub(super) fn set_awaited(&mut self, ip: u64) {
        let (chunk, at) = split(ip);
        self.chunks.entry(chunk).or_default().awaited |= 1 << at;
    }

    /// Nothing waits for `ip` any more.
    pub(super) fn clear_awaited(&mut self, ip: u64) {
        let (key, at) = split(ip);
        if let Some(chunk) = self.chunks.get_mut(&key) {
            chunk.awaited &= !(1 << at);
            self.free_if_empty(key);
        }
    }

    fn free_if_empty(&mut self, key: u64) {
        if self
            .chunks
            .get(&key)
            .is_some_and(|c| c.live | c.awaited == 0)
        {
            self.chunks.remove(&key);
        }
    }

    /// Addresses that have a translation.
    pub(super) fn resident(&self) -> usize {
        let live = self.chunks.values().map(|c| c.live.count_ones() as usize);
        live.sum()
    }

    pub(super) fn clear(&mut self) {
        // Not `clear`, which keeps the table at its largest.
        self.chunks = HashMap::new();
    }

    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place(map: &mut Addresses, unit: &[(u64, usize)]) {
        map.place(unit.iter().copied(), |ip, _| {
            panic!("nothing waits for {ip:#x}")
        });
    }

    #[test]
    fn a_unit_across_chunks_is_found_at_every_address_and_nowhere_else() {
        let mut map = Addresses::default();
        place(&mut map, &[(0x103f, 7), (0x1040, 8), (0x2000, 9)]);
        let translated = map.probe();
        for (ip, word) in [
            (0x103f, Some(7)),
            (0x1040, Some(8)),
            (0x2000, Some(9)),
            (0x103e, None),
            (0x1041, None),
            (0x3000, None),
        ] {
            assert_eq!(map.word(ip), word, "{ip:#x}");
            assert_eq!(translated(ip), word.is_some(), "{ip:#x}");
        }
        drop(translated);
        assert_eq!(map.resident(), 3);
    }

    #[test]
    fn dropping_a_unit_leaves_an_address_placed_again() {
        let mut map = Addresses::default();
        place(&mut map, &[(0x1000, 0), (0x1001, 1)]);
        place(&mut map, &[(0x1001, 10)]);
        let (mut gone, mut moved) = (Vec::new(), Vec::new());
        map.drop_unit(
            [0x1000, 0x1001, 0x5000].into_iter(),
            0..4,
            |ip, what| match what {
                Dropped::Gone => gone.push(ip),
                Dropped::Moved => moved.push(ip),
            },
        );
        assert_eq!((gone, moved), (vec![0x1000], vec![0x1001]));
        assert_eq!((map.word(0x1000), map.word(0x1001)), (None, Some(10)));
        map.drop_unit([0x1001].into_iter(), 10..11, |_, _| {});
        assert!(map.is_empty(), "an empty chunk is given back");
    }

    #[test]
    fn a_waiting_address_is_reported_once() {
        let mut map = Addresses::default();
        map.set_awaited(0x1005);
        assert_eq!(map.word(0x1005), None);
        let mut found = Vec::new();
        for _ in 0..2 {
            map.place([(0x1004, 3), (0x1005, 4)].into_iter(), |ip, word| {
                found.push((ip, word));
            });
        }
        assert_eq!(found, [(0x1005, 4)]);
        map.drop_unit([0x1004, 0x1005].into_iter(), 0..9, |_, _| {});
        map.set_awaited(0x9000);
        map.clear_awaited(0x9000);
        map.clear_awaited(0x1004);
        assert!(map.is_empty());
    }

    /// Units through the same chunk, in any order of address: every address
    /// keeps the word it was given last, wherever the others are packed.
    #[test]
    fn a_chunk_keeps_each_word_with_its_address() {
        let mut map = Addresses::default();
        let mut expected = [None; BYTES];
        for (unit, step) in [7_usize, 3, 13, 5].into_iter().enumerate() {
            let words = unit * 100;
            let all: Vec<(u64, usize)> = (0..BYTES)
                .step_by(step)
                .rev()
                .map(|at| (0x4000 + at as u64, words + at))
                .collect();
            place(&mut map, &all);
            for &(ip, word) in &all {
                expected[(ip - 0x4000) as usize] = Some(word);
            }
        }
        let has = |map: &Addresses| -> Vec<Option<usize>> {
            (0..BYTES as u64).map(|at| map.word(0x4000 + at)).collect()
        };
        assert_eq!(has(&map), expected);
        // The second unit goes, but only where nothing replaced it.
        let ips = (0..BYTES as u64).step_by(3).map(|at| 0x4000 + at);
        map.drop_unit(ips, 100..200, |_, _| {});
        for word in &mut expected {
            word.take_if(|word| (100..200).contains(word));
        }
        assert_eq!(has(&map), expected);
        assert_eq!(map.resident(), expected.iter().flatten().count());
    }
}
