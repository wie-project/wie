//! The units in a code cache, and which guest addresses they translate.
//!
//! Every instruction of a unit is an address the guest may come back in at. The
//! unit itself lists them, in order, and is shared by every guest process that
//! placed it. So what is kept here for a unit is only which chunks of [`BYTES`]
//! guest bytes it has instructions in: a few entries, not one per instruction.

use std::sync::Arc;

use foldhash::{HashMap, HashMapExt};

use super::lists::{Lists, table_bytes};
use super::store::Template;

/// Guest bytes one chunk covers: a bit of a `u64` each.
pub(super) const BYTES: usize = 64;

/// The chunk `ip` is in, and its place there.
fn split(ip: u64) -> (u64, usize) {
    (ip / BYTES as u64, (ip % BYTES as u64) as usize)
}

/// The places whose bit is set, lowest first.
fn bits(mut set: u64) -> impl Iterator<Item = usize> {
    std::iter::from_fn(move || {
        let at = set.trailing_zeros() as usize;
        set &= set.wrapping_sub(1);
        (at < BYTES).then_some(at)
    })
}

/// The chunks `unit` has instructions in, and which of their addresses.
fn chunks(unit: &Template) -> impl Iterator<Item = (u64, u64)> + '_ {
    let mut ips = unit.entries(0).map(|(ip, _)| split(ip)).peekable();
    std::iter::from_fn(move || {
        let (key, first) = ips.next()?;
        let mut set = 1_u64 << first;
        while let Some((_, at)) = ips.next_if(|&(other, _)| other == key) {
            set |= 1 << at;
        }
        Some((key, set))
    })
}

/// A unit whose words are in the cache.
pub(super) struct Held {
    /// Its first word, which is also its name here: no two units share one
    /// until the words of the first are handed out again.
    pub(super) at: usize,
    pub(super) unit: Arc<Template>,
    /// Whether its addresses are translated by it. Not after a drop, but the
    /// words stay, and a fault in them still names a guest instruction.
    live: bool,
}

/// What became of one address of a unit that is dropped.
pub(super) enum Dropped {
    /// It has no translation any more.
    Gone,
    /// Another unit translates it too, and that translation stays.
    Moved,
}

pub(super) struct Units {
    /// Per segment of the cache, the units in its words, in order.
    segments: Vec<Vec<Held>>,
    segment_words: usize,
    /// How many of them are live.
    live: usize,
    /// Per chunk, the first word of each live unit with an instruction in it. The
    /// last one that has an address is the one that translates it.
    chunks: Lists,
    /// Per chunk, the addresses a stub or an unlinked trampoline may be waiting
    /// for, as a bit each. None of them has a translation.
    awaited: HashMap<u64, u64>,
}

impl Units {
    pub(super) fn new(segment_words: usize, segments: usize) -> Self {
        Self {
            segments: (0..segments).map(|_| Vec::new()).collect(),
            segment_words: segment_words.max(1),
            live: 0,
            chunks: Lists::new(),
            awaited: HashMap::new(),
        }
    }

    /// Heap bytes of the lists. The units are shared and count as the store's.
    pub(super) fn footprint(&self) -> usize {
        let held: usize = self.segments.iter().map(Vec::capacity).sum();
        held * size_of::<Held>() + self.chunks.bytes() + table_bytes(&self.awaited)
    }

    /// Units that are live.
    pub(super) fn len(&self) -> usize {
        self.live
    }

    pub(super) fn iter_live(&self) -> impl Iterator<Item = &Held> {
        self.segments.iter().flatten().filter(|held| held.live)
    }

    /// The units in the words of segment `segment`, dropped ones too.
    pub(super) fn in_segment(&self, segment: usize) -> &[Held] {
        self.segments.get(segment).map_or(&[], Vec::as_slice)
    }

    /// The live ones of them, by name.
    pub(super) fn live_in(&self, segment: usize) -> Vec<usize> {
        let held = self.in_segment(segment).iter();
        held.filter(|held| held.live).map(|held| held.at).collect()
    }

    /// The unit whose words `word` is among, live or not.
    pub(super) fn at_word(&self, word: usize) -> Option<&Held> {
        let held = self.in_segment(word / self.segment_words);
        held.get(held.partition_point(|h| h.at <= word).checked_sub(1)?)
    }

    /// The live unit with the name `at`.
    pub(super) fn get(&self, at: usize) -> Option<&Arc<Template>> {
        let held = self.at_word(at)?;
        (held.at == at && held.live).then_some(&held.unit)
    }

    /// First cache word of the translation of `ip`.
    pub(super) fn word(&self, ip: u64) -> Option<usize> {
        let units = self.chunks.newest_first(split(ip).0);
        units
            .filter_map(|at| Some(at + self.get(at)?.word(ip)?))
            .next()
    }

    /// Which addresses of the chunk around `ip` are translated, as a bit each.
    pub(super) fn neighbours(&self, ip: u64) -> u64 {
        self.translated(split(ip).0)
    }

    /// Which addresses of the chunk `key` are translated, as a bit each.
    fn translated(&self, key: u64) -> u64 {
        let units = self.chunks.newest_first(key);
        units
            .filter_map(|at| self.get(at))
            .fold(0, |set, unit| set | unit.addresses_in(key * BYTES as u64))
    }

    /// Record `unit`, whose first word is `at`, behind every other of its
    /// segment. It translates its addresses from now on. Tells `woken` about the
    /// ones that something waited for.
    pub(super) fn place(&mut self, at: usize, unit: &Arc<Template>, mut woken: impl FnMut(u64)) {
        for (key, new) in chunks(unit) {
            self.chunks.push(key, at);
            for place in bits(self.take_awaited(key, new)) {
                woken(key * BYTES as u64 + place as u64);
            }
        }
        let segment = (at / self.segment_words).min(self.segments.len() - 1);
        self.segments[segment].push(Held {
            at,
            unit: Arc::clone(unit),
            live: true,
        });
        self.live += 1;
    }

    /// Take the translations of the live unit `at` away, and tell `each` about
    /// every one of its addresses. Its words stay.
    pub(super) fn drop_unit(
        &mut self,
        at: usize,
        mut each: impl FnMut(u64, Dropped),
    ) -> Option<Arc<Template>> {
        let unit = Arc::clone(self.get(at)?);
        let segment = &mut self.segments[at / self.segment_words];
        let index = segment.partition_point(|held| held.at < at);
        segment[index].live = false;
        self.live -= 1;
        for (key, had) in chunks(&unit) {
            let first = key * BYTES as u64;
            let _last = self.chunks.retain(key, |other| other != at);
            let left = self.translated(key);
            for place in bits(had) {
                let what = if left >> place & 1 == 0 {
                    Dropped::Gone
                } else {
                    Dropped::Moved
                };
                each(first + place as u64, what);
            }
        }
        Some(unit)
    }

    /// Take every translation away. The words stay.
    pub(super) fn drop_all(&mut self) {
        // Not `clear`, which keeps the tables at their largest.
        self.chunks = Lists::new();
        self.awaited = HashMap::new();
        for held in self.segments.iter_mut().flatten() {
            held.live = false;
        }
        self.live = 0;
    }

    /// The words of `segment` are handed out again.
    pub(super) fn free_segment(&mut self, segment: usize) {
        debug_assert!(self.live_in(segment).is_empty());
        self.segments[segment].clear();
    }

    /// Something waits for `ip` to be translated: the next [`Self::place`]
    /// of it finds that out.
    pub(super) fn set_awaited(&mut self, ip: u64) {
        let (chunk, at) = split(ip);
        *self.awaited.entry(chunk).or_default() |= 1 << at;
    }

    /// Nothing waits for `ip` any more.
    pub(super) fn clear_awaited(&mut self, ip: u64) {
        let (key, at) = split(ip);
        let _was = self.take_awaited(key, 1 << at);
    }

    /// Nothing waits for the addresses `places` of the chunk `key` any more. The
    /// ones of them that something waited for.
    fn take_awaited(&mut self, key: u64, places: u64) -> u64 {
        let Some(awaited) = self.awaited.get_mut(&key) else {
            return 0;
        };
        let taken = *awaited & places;
        *awaited &= !places;
        if *awaited == 0 {
            let _empty = self.awaited.remove(&key);
        }
        taken
    }

    /// Addresses that have a translation.
    #[cfg(test)]
    pub(super) fn resident(&self) -> usize {
        let live = self.chunks.keys().map(|key| self.translated(key));
        live.map(|set| set.count_ones() as usize).sum()
    }

    /// Whether nothing is translated or waited for.
    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.chunks.is_empty() && self.awaited.is_empty() && self.live == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::a64::Unit;

    /// A unit of 100 words at `at`, with these addresses and words of the cache.
    fn unit(at: usize, entries: &[(u64, usize)]) -> Arc<Template> {
        let unit = Unit {
            code: vec![0; 100],
            entries: entries.to_vec(),
            ..Unit::default()
        };
        Arc::new(Template::at(at, unit))
    }

    fn place(map: &mut Units, at: usize, entries: &[(u64, usize)]) {
        map.place(at, &unit(at, entries), |ip| {
            panic!("nothing waits for {ip:#x}")
        });
    }

    /// The addresses that went, and the ones another unit still has.
    fn dropped(map: &mut Units, at: usize) -> (Vec<u64>, Vec<u64>) {
        let (mut gone, mut moved) = (Vec::new(), Vec::new());
        let unit = map.drop_unit(at, |ip, what| match what {
            Dropped::Gone => gone.push(ip),
            Dropped::Moved => moved.push(ip),
        });
        assert!(unit.is_some(), "the unit was live");
        (gone, moved)
    }

    #[test]
    fn a_unit_across_chunks_is_found_at_every_address_and_nowhere_else() {
        let mut map = Units::new(1000, 2);
        place(&mut map, 7, &[(0x103f, 7), (0x1040, 8), (0x2000, 9)]);
        for (ip, word) in [
            (0x103f, Some(7)),
            (0x1040, Some(8)),
            (0x2000, Some(9)),
            (0x103e, None),
            (0x1041, None),
            (0x3000, None),
        ] {
            assert_eq!(map.word(ip), word, "{ip:#x}");
            assert_eq!(map.neighbours(ip) >> (ip % 64) & 1 == 1, word.is_some());
        }
        assert_eq!(map.resident(), 3);
    }

    /// Whichever of two units through an address goes first, the other one
    /// translates it from then on.
    #[test]
    fn an_address_of_two_units_stays_until_both_are_gone() {
        for first in [0, 100] {
            let mut map = Units::new(1000, 1);
            place(&mut map, 0, &[(0x1000, 0), (0x1001, 1)]);
            place(&mut map, 100, &[(0x1001, 110), (0x1002, 111)]);
            assert_eq!(map.word(0x1001), Some(110), "the later unit has it");

            let (gone, moved) = dropped(&mut map, first);
            let (alone, left) = if first == 0 {
                (0x1000, 110)
            } else {
                (0x1002, 1)
            };
            assert_eq!((gone, moved), (vec![alone], vec![0x1001]));
            assert_eq!((map.word(alone), map.word(0x1001)), (None, Some(left)));

            assert!(map.drop_unit(first, |_, _| {}).is_none(), "only once");
            let (gone, moved) = dropped(&mut map, 100 - first);
            assert_eq!((gone.len(), moved.len()), (2, 0));
            assert!(map.is_empty(), "an empty chunk is given back");
            assert!(map.at_word(5).is_some_and(|held| held.at == 0));
        }
    }

    #[test]
    fn a_waiting_address_is_reported_once() {
        let mut map = Units::new(1000, 1);
        map.set_awaited(0x1005);
        assert_eq!(map.word(0x1005), None);
        let mut found = Vec::new();
        for at in [0, 100] {
            let unit = unit(at, &[(0x1004, at + 3), (0x1005, at + 4)]);
            map.place(at, &unit, |ip| found.push(ip));
        }
        assert_eq!(found, [0x1005]);
        let _both = (dropped(&mut map, 0), dropped(&mut map, 100));
        map.set_awaited(0x9000);
        map.clear_awaited(0x9000);
        map.clear_awaited(0x1004);
        assert!(map.is_empty());
    }

    /// Units through the same chunk: every address has the word of the last
    /// unit with it that is left.
    #[test]
    fn a_chunk_keeps_each_word_with_its_address() {
        let mut map = Units::new(1000, 1);
        let steps = [7_usize, 3, 13, 5];
        for (index, step) in steps.into_iter().enumerate() {
            let entries: Vec<(u64, usize)> = (0..BYTES)
                .step_by(step)
                .map(|at| (0x4000 + at as u64, index * 100 + at))
                .collect();
            place(&mut map, index * 100, &entries);
        }
        let expect = |map: &Units, units: &[usize]| {
            for at in 0..BYTES {
                let last = units.iter().rev().find(|&&unit| at % steps[unit] == 0);
                let word = last.map(|unit| unit * 100 + at);
                assert_eq!(map.word(0x4000 + at as u64), word, "{at} of {units:?}");
            }
        };
        expect(&map, &[0, 1, 2, 3]);
        let _second = dropped(&mut map, 100);
        expect(&map, &[0, 2, 3]);
        let _last = dropped(&mut map, 300);
        expect(&map, &[0, 2]);
    }
}
