//! The code cache's bookkeeping: where each translation lives, every direct
//! branch into it, and the trampolines that keep such a branch valid when the
//! words it reaches are taken away.
//!
//! Split from [`crate::vm::cpu_engine`] because none of it touches the VM: each
//! method returns the words the engine then writes, which is what makes a
//! segment recycle or a range drop testable without a hypervisor.
//!
//! # Why the branches are indexed by their target
//!
//! A direct branch is a single AArch64 `b`/`bl` word that names its destination
//! for good, so the destination's words may not be reused while any `b` into
//! them survives. Only the unit that emitted the branch knows where it is, and
//! only the target's address says when it goes: the two lists have to be linked
//! from the target, or taking one address away means asking every unit in the
//! cache whether it happened to branch into it. That scan is what made a
//! recycle fall back to dropping the whole cache.
//!
//! A caller is not dropped when its target goes; it is pointed at a
//! *trampoline*, a two-part slot in a region no segment recycles: the first word
//! is the branch (into the trampoline's own body while the target is untranslated,
//! into the target's translation once it is), the rest loads the guest address
//! and stops with [`crate::a64::EXIT_LOOKUP`]. Re-entering the target costs one
//! extra branch, and the caller keeps working.

use std::collections::BTreeSet;

use ahash::AHashMap;
use smallvec::{SmallVec, smallvec};

use crate::a64::{Unit, branch_word, lookup_trampoline};

/// Words in one cache segment, at most: the cache is recycled this much at a
/// time, so the cost of an overflow is one segment's translations, not all of
/// them.
const SEGMENT_WORDS: usize = 1 << 14;
/// Most segments a cache is split into. Beyond this the lists `recycle` walks
/// per segment cost more than the cache it protects.
const SEGMENTS: usize = 64;
/// Words of re-lookup trampolines, above every segment. A slot is eight words
/// (a branch, `mov_imm` in at most four, the trap), so this holds 16384
/// addresses whose words were taken away while a caller still branched into
/// them — many cache cycles' worth, and an eviction hands them all back.
const TRAMP_WORDS: usize = 1 << 17;
/// Words one trampoline slot reserves: `lookup_trampoline` needs at most six.
const TRAMP_SLOT: usize = 8;

/// Words to write into the cache: where, and what.
pub(super) struct Write {
    pub(super) at: usize,
    pub(super) words: SmallVec<[u32; 8]>,
}

impl Write {
    fn word(at: usize, word: u32) -> Self {
        Self {
            at,
            words: smallvec![word],
        }
    }
}

/// One unit placed in the cache: every guest address it translated.
///
/// A unit is keyed by the address it was entered at, but it holds the words of
/// its whole body, so the addresses it translated go together: dropping one and
/// leaving the others reachable leaves the rest of the unit's words running the
/// bytes the guest has since replaced.
struct Placed {
    ips: Vec<u64>,
}

/// A target whose words have gone while units still branch into them.
struct Tramp {
    /// Cache word of the slot: `at` holds the branch, `at + 1` the body.
    at: usize,
    /// Whether `at` currently branches into the target's translation.
    linked: bool,
}

/// Where every translation lives, and every direct branch into one.
pub(super) struct CodeMap {
    /// Guest address → `(first word of its translation, instructions)`.
    translated: AHashMap<u64, (usize, usize)>,
    /// The same guest addresses, sorted, so a range drop is a tree range
    /// instead of one pass over every translation the cache holds.
    ips: BTreeSet<u64>,
    /// The units the cache holds, by id, each with every address it translated:
    /// what makes a drop take a unit whole.
    placed: AHashMap<u64, Placed>,
    /// Guest address → the id of the placement that owns it now. A later
    /// placement of one address owns it, so the unit that translated it first
    /// may no longer take it down.
    owner: AHashMap<u64, u64>,
    /// Id of the next placement. Two placements of one address are told apart
    /// by it, and it never repeats.
    next_unit: u64,
    /// Per-segment `(cache word, guest address)` sorted by word: the way back
    /// from a faulting host instruction to the guest one. An entry outlives the
    /// translation it names, because the words do: a fault in them still
    /// attributes to the guest instruction that formed them.
    origins: Vec<Vec<(usize, u64)>>,
    /// Per segment, the ids of the units whose words it holds. A segment's list
    /// is what `recycle` walks: a placement left in it would drop the live
    /// translation of the next incarnation of that address.
    segment_units: Vec<Vec<u64>>,
    /// Per segment, the guest addresses its own units compiled a direct branch
    /// into. The branches live in that segment's words, so they go with it and
    /// this is the list to prune [`Self::sites`] by.
    cross_targets: Vec<Vec<u64>>,
    /// Lookup stubs waiting for a target, keyed by it:
    /// `target_ip -> [(stub word, the stub's segment)]`. Back-patched to
    /// `b target_word` as soon as the target is translated.
    patch_sites: AHashMap<u64, SmallVec<[(usize, usize); 4]>>,
    /// The inverse: `target_ip -> [(branch word, the segment that owns it)]`.
    /// Taking a target's words away means visiting exactly its callers.
    sites: AHashMap<u64, SmallVec<[(usize, usize); 4]>>,
    /// Re-lookup trampolines, one per target whose words went away while a
    /// caller still branched into them.
    tramps: AHashMap<u64, Tramp>,
    /// Trampoline words handed out.
    tramp_used: usize,
    /// First word of the trampoline region, and its length.
    tramp_base: usize,
    tramp_limit: usize,
    segment_words: usize,
    /// Next free word, which is also `segment * segment_words + offset` within
    /// the segment being filled.
    words: usize,
}

impl CodeMap {
    /// A map for a cache of `capacity` words.
    pub(super) fn new(capacity: usize) -> Self {
        // A twentieth of the cache at most, and never so much that the segments
        // are left with nothing.
        let tramp = TRAMP_WORDS.min(capacity / 16);
        let body = capacity.saturating_sub(tramp).max(1);
        let segments = body.div_ceil(SEGMENT_WORDS).clamp(1, SEGMENTS);
        let segment_words = (body / segments).max(1);
        Self::with_parts(segment_words, segments, tramp)
    }

    /// `segments` segments of `segment_words` words, then `tramp` words of
    /// trampolines above them.
    fn with_parts(segment_words: usize, segments: usize, tramp: usize) -> Self {
        Self {
            translated: AHashMap::new(),
            ips: BTreeSet::new(),
            placed: AHashMap::new(),
            owner: AHashMap::new(),
            next_unit: 0,
            origins: vec![Vec::new(); segments],
            segment_units: vec![Vec::new(); segments],
            cross_targets: vec![Vec::new(); segments],
            patch_sites: AHashMap::new(),
            sites: AHashMap::new(),
            tramps: AHashMap::new(),
            tramp_used: 0,
            tramp_base: segment_words * segments,
            tramp_limit: tramp,
            segment_words,
            words: 0,
        }
    }

    /// Translations the cache holds.
    pub(super) fn resident(&self) -> usize {
        self.translated.len()
    }

    /// Words of the cache in use.
    pub(super) fn words(&self) -> usize {
        self.words
    }

    /// First word of the translation of `ip`, if it has one.
    pub(super) fn word_of(&self, ip: u64) -> Option<usize> {
        self.translated.get(&ip).map(|&(word, _)| word)
    }

    /// Guest instructions in the unit entered at `ip`, if it is translated.
    pub(super) fn instructions_at(&self, ip: u64) -> Option<usize> {
        self.translated.get(&ip).map(|&(_, len)| len)
    }

    /// Guest address of the translation covering `word`.
    pub(super) fn origin(&self, word: usize) -> Option<u64> {
        let seg = self.origins.get(word / self.segment_words.max(1))?;
        let pos = seg.partition_point(|&(w, _)| w <= word);
        pos.checked_sub(1).map(|i| seg[i].1)
    }

    /// Words in one segment — the cache is recycled that much at a time.
    pub(super) fn segment_size(&self) -> usize {
        self.segment_words
    }

    /// Words free in the segment being filled; zero once the cache is exactly
    /// full, where `words` is one past the last segment.
    pub(super) fn segment_left(&self) -> usize {
        if self.words / self.segment_words >= self.segment_units.len() {
            0
        } else {
            self.segment_words - self.words % self.segment_words
        }
    }

    /// True when `words` fit the free space left in the segment being filled.
    pub(super) fn fits(&self, words: usize) -> bool {
        words <= self.segment_left()
    }

    /// The segment [`Self::recycle_segment`] takes next: the one after the
    /// segment being filled, so the words being recycled are the coldest.
    pub(super) fn recycling(&self) -> usize {
        let filling = (self.words / self.segment_words).min(self.segment_units.len() - 1);
        (filling + 1) % self.segment_units.len()
    }

    /// Record `unit` as placed at `at`, and patch every stub and trampoline that
    /// was waiting for one of its addresses.
    pub(super) fn place(&mut self, at: usize, unit: Unit) -> Vec<Write> {
        let len = unit.entries.len();
        let seg = (at / self.segment_words).min(self.segment_units.len() - 1);
        let id = self.next_unit;
        self.next_unit = self.next_unit.saturating_add(1);
        let mut writes = Vec::new();
        self.words = at + unit.code.len();
        for (target, site) in unit.cross_sites {
            self.sites.entry(target).or_default().push((site, seg));
            self.cross_targets[seg].push(target);
        }
        for (target, stub) in unit.patch_sites {
            self.patch_sites
                .entry(target)
                .or_default()
                .push((stub, seg));
        }
        let mut unit_origins: SmallVec<[(usize, u64); 128]> = SmallVec::with_capacity(len);
        let mut unit_ips: Vec<u64> = Vec::with_capacity(len);
        for (ip, word) in unit.entries {
            self.translated.insert(ip, (word, len));
            self.ips.insert(ip);
            self.owner.insert(ip, id);
            unit_ips.push(ip);
            unit_origins.push((word, ip));
            if let Some(sites) = self.patch_sites.remove(&ip) {
                for (stub, stub_seg) in sites {
                    if let Some(branch) = branch_word(word as i64 - stub as i64) {
                        writes.push(Write::word(stub, branch));
                        self.sites.entry(ip).or_default().push((stub, stub_seg));
                        self.cross_targets[stub_seg].push(ip);
                    }
                }
            }
            // The address had a trampoline because an earlier incarnation of it
            // was taken away: point it at the new words.
            if let Some(tramp) = self.tramps.get_mut(&ip)
                && !tramp.linked
                && let Some(branch) = branch_word(word as i64 - tramp.at as i64)
            {
                tramp.linked = true;
                writes.push(Write::word(tramp.at, branch));
            }
        }
        // Sort by `(word, ip)` and keep the last `ip` per `word`, matching
        // address-order overwrite for 0-word instructions (`nop`) while keeping
        // `origins[seg]` strictly sorted by `word`.
        unit_origins.sort_unstable();
        let seg_origins = &mut self.origins[seg];
        for (word, ip) in unit_origins {
            if let Some(last) = seg_origins.last_mut()
                && last.0 == word
            {
                last.1 = ip;
            } else {
                seg_origins.push((word, ip));
            }
        }
        self.placed.insert(id, Placed { ips: unit_ips });
        self.segment_units[seg].push(id);
        writes
    }

    /// Take every unit holding a guest address in `[addr, end)` out of the maps,
    /// pointing every surviving branch into them at a trampoline.
    ///
    /// `None` when the trampoline region is full: the engine falls back to
    /// [`Self::evict`], which cannot be wrong, only expensive.
    pub(super) fn drop_range(&mut self, addr: u64, end: u64) -> Option<(Vec<u64>, Vec<Write>)> {
        let dropped = self.drop_translations(addr, end);
        let mut writes = Vec::new();
        for &ip in &dropped {
            writes.extend(self.orphan(ip)?);
        }
        Some((dropped, writes))
    }

    /// Take every unit that translated a guest address in `[start, end)` out of
    /// the maps, and return the addresses whose translation went.
    ///
    /// The units go whole. A unit is keyed by the address it was entered at but
    /// holds the words of its entire body, so dropping only the addresses the
    /// range names leaves the rest of that body reachable at its other entries —
    /// and that is exactly a pre-patch instruction the guest can still execute.
    /// V8 rewrites a function's bytes, flushes the range of the new bytes, and
    /// every address outside the flush but inside a unit it shared keeps running
    /// the old ones.
    ///
    /// The words stay in the cache, and so do their `origins` entries: only
    /// [`Self::recycle_segment`] and [`Self::evict`] hand words back, so until
    /// then a fault in a word of a dropped unit must still name the guest
    /// instruction it formed.
    pub(super) fn drop_translations(&mut self, start: u64, end: u64) -> Vec<u64> {
        // The sorted index is the whole point: the addresses in the range are
        // found in `log n` and only the units that own them are visited, where
        // filtering the map's keys walked every translation on every flush.
        let units: BTreeSet<u64> = self
            .ips
            .range(start..end)
            .filter_map(|ip| self.owner.get(ip).copied())
            .collect();
        let mut dropped = Vec::new();
        for id in units {
            dropped.extend(self.drop_unit(id));
        }
        dropped.sort_unstable();
        dropped
    }

    /// Take every address the placement `id` still owns out of the maps.
    ///
    /// An address a later placement owns is left to it: the unit whose words
    /// went may not take down the translation that replaced it.
    fn drop_unit(&mut self, id: u64) -> Vec<u64> {
        let Some(placed) = self.placed.remove(&id) else {
            return Vec::new();
        };
        let mut dropped = Vec::with_capacity(placed.ips.len());
        for ip in placed.ips {
            if self.owner.get(&ip) != Some(&id) {
                continue;
            }
            self.owner.remove(&ip);
            self.translated.remove(&ip);
            self.ips.remove(&ip);
            dropped.push(ip);
        }
        dropped
    }

    /// Recycle segment `next`, pointing every surviving branch into it at a
    /// trampoline.
    ///
    /// `None` as [`Self::drop_range`].
    pub(super) fn recycle_segment(&mut self, next: usize) -> Option<(Vec<u64>, Vec<Write>)> {
        // This segment's own branches go with its words, so its callers are no
        // longer callers at all — and they are pruned first, so the addresses
        // below are repaired only for callers that survive.
        for target in std::mem::take(&mut self.cross_targets[next]) {
            let mut empty = false;
            if let Some(list) = self.sites.get_mut(&target) {
                list.retain(|&mut (_, seg)| seg != next);
                empty = list.is_empty();
            }
            if empty {
                self.sites.remove(&target);
            }
        }
        // Only the placements that still live here: an address dropped from this
        // segment's words and translated again elsewhere is owned by the newer
        // placement, and recycling the stale one would take a live translation
        // away — the words it names are not the words being reused.
        let ids = std::mem::take(&mut self.segment_units[next]);
        let mut recycled = Vec::new();
        for id in ids {
            recycled.extend(self.drop_unit(id));
        }
        let mut writes = Vec::new();
        for &ip in &recycled {
            writes.extend(self.orphan(ip)?);
        }
        recycled.sort_unstable();
        // A stub whose segment is gone can never be patched: its caller went
        // with it.
        self.patch_sites.retain(|_, list| {
            list.retain(|&mut (_, seg)| seg != next);
            !list.is_empty()
        });
        self.origins[next].clear();
        self.words = next * self.segment_words;
        Some((recycled, writes))
    }

    /// Drop every translation and rewind the cache.
    pub(super) fn evict(&mut self) {
        self.translated.clear();
        self.ips.clear();
        self.placed.clear();
        self.owner.clear();
        self.next_unit = 0;
        for list in &mut self.origins {
            list.clear();
        }
        for list in &mut self.segment_units {
            list.clear();
        }
        for list in &mut self.cross_targets {
            list.clear();
        }
        self.patch_sites.clear();
        self.sites.clear();
        self.tramps.clear();
        self.tramp_used = 0;
        self.words = 0;
    }

    /// Take every direct branch into `ip` back to a lookup, now that its words
    /// are going: its trampoline stops pointing at them and each caller is
    /// pointed at the trampoline.
    ///
    /// `None` when the trampoline region is full.
    fn orphan(&mut self, ip: u64) -> Option<Vec<Write>> {
        let mut writes = Vec::new();
        if let Some(tramp) = self.tramps.get_mut(&ip)
            && tramp.linked
        {
            tramp.linked = false;
            writes.push(Write::word(tramp.at, branch_word(1)?));
        }
        let Some(sites) = self.sites.remove(&ip) else {
            return Some(writes);
        };
        let (at, fresh) = self.trampoline(ip)?;
        writes.extend(fresh);
        for (site, _) in sites {
            writes.push(Write::word(site, branch_word(at as i64 - site as i64)?));
        }
        Some(writes)
    }

    /// The trampoline for `ip`, made if it has none, and the words that create
    /// it when it is new.
    fn trampoline(&mut self, ip: u64) -> Option<(usize, Option<Write>)> {
        if let Some(tramp) = self.tramps.get(&ip) {
            return Some((tramp.at, None));
        }
        if self.tramp_used + TRAMP_SLOT > self.tramp_limit {
            return None;
        }
        let at = self.tramp_base + self.tramp_used;
        self.tramp_used += TRAMP_SLOT;
        let words = lookup_trampoline(ip);
        debug_assert!(words.len() <= TRAMP_SLOT, "trampoline overruns its slot");
        self.tramps.insert(ip, Tramp { at, linked: false });
        Some((at, Some(Write { at, words })))
    }
}

/// Drop every translation whose guest address is in `[start, end)` and return
/// those addresses, so the caller can clear their lookup slots.
///
/// The words the translations occupy stay in the cache (they are named by
/// `origins` and by the shadow stack, and the code cache only ever grows until
/// it is recycled); a range drop only takes the route back to them away, and
/// the next lookup re-reads the guest's bytes and translates again.
#[cfg(test)]
mod tests {
    use super::*;

    /// A cache of `segments` segments of `segment_words` words, eight
    /// trampoline slots above them.
    fn cache(segment_words: usize, segments: usize) -> CodeMap {
        CodeMap::with_parts(segment_words, segments, 8 * TRAMP_SLOT)
    }

    /// A unit of `words` words holding `entries`, branching straight into
    /// `sites`, with a lookup stub waiting for `stubs`.
    fn unit(
        words: usize,
        entries: &[(u64, usize)],
        sites: &[(u64, usize)],
        stubs: &[(u64, usize)],
    ) -> Unit {
        Unit {
            code: vec![0; words],
            entries: entries.to_vec(),
            cross_sites: sites.iter().copied().collect(),
            patch_sites: stubs.iter().copied().collect(),
        }
    }

    /// A cache with one translation in each segment, and a caller in the
    /// second segment that branches straight into the first one's.
    ///
    /// Words: `[0, 4)` holds `0x1000`, `[4, 8)` holds `0x1010` (both in
    /// segment 0), `[8, 12)` holds `0x1020`, whose word 9 branches to `0x1000`.
    fn two_segments() -> CodeMap {
        let mut map = cache(8, 2);
        refill(&mut map);
        map
    }

    fn refill(map: &mut CodeMap) {
        assert!(map.place(0, unit(4, &[(0x1000, 0)], &[], &[])).is_empty());
        assert!(map.place(4, unit(4, &[(0x1010, 4)], &[], &[])).is_empty());
        map.place(8, unit(4, &[(0x1020, 8)], &[(0x1000, 9)], &[]));
    }

    fn write_at(writes: &[Write], at: usize) -> Option<u32> {
        writes
            .iter()
            .find(|w| w.at == at)
            .map(|w| *w.words.first().unwrap())
    }

    fn words_at(writes: &[Write], at: usize) -> Option<SmallVec<[u32; 8]>> {
        writes.iter().find(|w| w.at == at).map(|w| w.words.clone())
    }

    /// The flush a patched function needs: what the range names is gone, and
    /// everything outside it still translates for free.
    #[test]
    fn dropping_a_range_keeps_what_is_outside_it() {
        let mut map = cache(32, 2);
        map.place(0, unit(4, &[(0x1000, 0)], &[], &[]));
        map.place(4, unit(4, &[(0x1010, 4)], &[], &[]));
        map.place(8, unit(4, &[(0x1020, 8)], &[], &[]));
        map.place(12, unit(4, &[(0x2000, 12)], &[], &[]));

        let (dropped, writes) = map
            .drop_range(0x1010, 0x1030)
            .expect("nothing branches into the range");
        assert!(writes.is_empty());
        assert_eq!(dropped, [0x1010, 0x1020]);
        assert_eq!(map.resident(), 2);
        assert_eq!(map.word_of(0x1000), Some(0));
        assert_eq!(map.word_of(0x2000), Some(12));
        // The range index is a mirror of the map, not a hint: a stale address
        // left in it would make a later drop remove nothing and report a
        // translation that is gone.
        assert_eq!(map.ips.iter().copied().collect::<Vec<u64>>(), [0x1000, 0x2000]);
        // The words themselves stay in the cache, so their `origins` entries
        // are the only route back from a fault address: a fault in a dropped
        // unit's words must still name the instruction that formed them, or it
        // attributes to the nearest *earlier* survivor of the same segment.
        assert_eq!(map.origin(4), Some(0x1010));
        assert_eq!(map.origin(8), Some(0x1020));
        assert_eq!(map.origin(0), Some(0x1000));
        assert_eq!(map.origin(12), Some(0x2000));
    }

    /// A range that names one instruction of a unit takes the whole unit: the
    /// rest of its addresses reach the same words, and those words are the bytes
    /// the guest has since replaced.
    #[test]
    fn a_range_drop_takes_the_whole_unit_it_names() {
        let mut map = cache(8, 1);
        // One unit, four addresses in words `[0, 4)`: a function body.
        map.place(
            0,
            unit(
                4,
                &[(0x1000, 0), (0x1001, 1), (0x1002, 2), (0x1003, 3)],
                &[],
                &[],
            ),
        );
        // A neighbour entered on its own address, outside the range.
        map.place(4, unit(4, &[(0x1004, 4)], &[], &[]));

        let (dropped, _) = map
            .drop_range(0x1002, 0x1003)
            .expect("nothing branches into the range");
        assert_eq!(
            dropped,
            [0x1000, 0x1001, 0x1002, 0x1003],
            "every address of the named unit goes, not just the subrange"
        );
        assert_eq!(map.resident(), 1);
        assert_eq!(map.word_of(0x1004), Some(4), "the neighbour is untouched");
        // And the words stay, so the whole unit's `origins` entries stay: the
        // guest instructions that formed them are still the attribution.
        assert_eq!(map.origin(0), Some(0x1000));
        assert_eq!(map.origin(3), Some(0x1003));
    }

    /// Dropping an address and translating it again elsewhere must not let the
    /// old segment's recycle take the new translation with it: the words being
    /// reused are the old ones, not the ones the new placement named.
    #[test]
    fn recycling_a_segment_keeps_a_translation_replaced_in_another_one() {
        let mut map = cache(8, 2);
        map.place(0, unit(4, &[(0x1000, 0)], &[], &[]));
        map.place(4, unit(4, &[(0x1010, 4)], &[], &[]));

        // The guest patches `0x1000`: its unit goes, the words stay.
        map.drop_range(0x1000, 0x1001).expect("a slot is free");
        assert_eq!(map.word_of(0x1000), None);
        // The next execution of it translates again, in the segment being
        // filled — segment 1, not the one its old words sit in.
        map.place(8, unit(4, &[(0x1000, 8)], &[], &[]));
        assert_eq!(map.word_of(0x1000), Some(8));

        let (recycled, _) = map.recycle_segment(0).expect("nothing survives to repair");
        assert_eq!(recycled, [0x1010], "only what still lives in segment 0");
        assert_eq!(
            map.word_of(0x1000),
            Some(8),
            "the re-placed translation is not segment 0's to drop"
        );
        assert_eq!(map.resident(), 1);
    }

    /// The sorted index must mirror the map through a drop that names nothing, a
    /// drop that names everything, and a re-translation of a dropped address.
    /// `evict` and `recycle` shift the same containers, so a divergence here is
    /// a translation that survives a flush — or a live one the index forgets,
    /// which would leave its published lookup slot pointing at code the engine
    /// still holds but no longer routes to.
    #[test]
    fn the_range_index_mirrors_the_map_through_drops_and_reinserts() {
        let mut map = cache(32, 2);
        for (index, ip) in [0x1000, 0x1010, 0x1020, 0x2000].into_iter().enumerate() {
            map.place(index * 4, unit(4, &[(ip, index * 4)], &[], &[]));
        }
        assert_eq!(map.ips.len(), map.translated.len());

        // A drop that names nothing changes nothing.
        let none = map.drop_translations(0x5000, 0x6000);
        assert!(none.is_empty());
        assert_eq!(map.ips.len(), map.translated.len());

        // Re-translating a dropped address puts it back in both, at its new word.
        map.drop_translations(0x1000, 0x1010);
        map.place(16, unit(4, &[(0x1000, 16)], &[], &[]));
        assert_eq!(
            map.ips.iter().copied().collect::<Vec<u64>>(),
            [0x1000, 0x1010, 0x1020, 0x2000]
        );
        assert_eq!(map.translated.len(), 4);

        // A drop of everything leaves the index empty and the words — with the
        // `origins` entries that name them — where they are: only a recycle or
        // an evict hands words back.
        let all = map.drop_translations(0, u64::MAX);
        assert_eq!(all.len(), 4);
        assert!(map.translated.is_empty());
        assert!(map.ips.is_empty());
        assert!(map.owner.is_empty());
        assert!(map.placed.is_empty());
        assert_eq!(
            map.origins.iter().map(Vec::len).sum::<usize>(),
            5,
            "every placed word keeps its origin"
        );
    }

    /// An instruction that emits no words leaves its address on the word the
    /// next one owns, and the address-order overwrite is what `origins` records.
    #[test]
    fn origins_keeps_the_address_that_owns_a_shared_word() {
        let mut map = cache(8, 1);
        // `0x1000` emits nothing: both addresses share word 0.
        map.place(0, unit(2, &[(0x1000, 0), (0x1001, 0)], &[], &[]));
        assert_eq!(map.origin(0), Some(0x1001), "the later address owns it");
    }

    /// A segment recycle must not throw the rest of the cache away: the caller
    /// in the other segment is pointed at a trampoline for the address it
    /// branched into, and stays valid when that address is translated again.
    #[test]
    fn recycling_a_segment_keeps_a_caller_in_the_next_one_valid() {
        let mut map = two_segments();
        assert_eq!(map.recycling(), 0);

        let (recycled, writes) = map.recycle_segment(0).expect("a trampoline slot is free");
        assert_eq!(recycled, [0x1000, 0x1010]);
        // The caller's own translation survives, so this was not a flush.
        assert_eq!(map.resident(), 1);
        assert_eq!(map.word_of(0x1020), Some(8));
        assert_eq!(map.word_of(0x1000), None);
        assert_eq!(map.words(), 0, "segment 0 is reused from its start");

        // A trampoline for the recycled address, and the caller's branch word
        // pointed at it instead of at words that are about to be reused.
        let tramp = map.tramps[&0x1000].at;
        assert_eq!(tramp, 16, "first slot of the trampoline region");
        assert_eq!(
            words_at(&writes, tramp),
            Some(lookup_trampoline(0x1000)),
            "the slot starts as a branch into its own body"
        );
        assert_eq!(
            write_at(&writes, 9),
            branch_word(tramp as i64 - 9),
            "the caller jumps to the trampoline"
        );
        assert!(!map.tramps[&0x1000].linked);

        // Re-translating the address links the trampoline to the new words, so
        // the surviving caller reaches them through it.
        let writes = map.place(0, unit(4, &[(0x1000, 0)], &[], &[]));
        assert_eq!(write_at(&writes, tramp), branch_word(0 - tramp as i64));
        assert!(map.tramps[&0x1000].linked);
        // And going away again un-links it, so no branch into the trampoline
        // follows a stale `b`.
        let (_, writes) = map.recycle_segment(0).expect("the slot is reused");
        assert_eq!(write_at(&writes, tramp), branch_word(1));
        assert!(!map.tramps[&0x1000].linked);
    }

    /// A freed range takes the same route: the callers survive and the words
    /// they used to reach are looked up the next time they run.
    #[test]
    fn dropping_a_range_points_a_caller_in_another_segment_at_a_trampoline() {
        let mut map = two_segments();
        let (dropped, writes) = map
            .drop_range(0x1000, 0x1001)
            .expect("a trampoline slot is free");
        assert_eq!(dropped, [0x1000]);
        // Everything outside the range is still translated.
        assert_eq!(map.resident(), 2);
        assert_eq!(map.word_of(0x1010), Some(4));
        assert_eq!(map.word_of(0x1020), Some(8));

        let tramp = map.tramps[&0x1000].at;
        assert_eq!(
            write_at(&writes, 9),
            branch_word(tramp as i64 - 9),
            "the caller jumps to the trampoline"
        );
        // The address is free of the trampoline once it is translated again.
        let writes = map.place(0, unit(4, &[(0x1000, 0)], &[], &[]));
        assert_eq!(write_at(&writes, tramp), branch_word(0 - tramp as i64));
    }

    /// A range whose callers are all in the same segment as the branch sites
    /// needs no trampoline at all: the sites go with the segment.
    #[test]
    fn a_range_with_no_caller_outside_it_needs_no_trampoline() {
        let mut map = two_segments();
        let (dropped, writes) = map.drop_range(0x1010, 0x1011).expect("nothing to repair");
        assert_eq!(dropped, [0x1010]);
        assert!(writes.is_empty());
        assert!(map.tramps.is_empty());
    }

    /// The region is finite, and running out of it is the one case that still
    /// asks for a full flush: a stale branch is worse than a re-translation.
    #[test]
    fn a_full_trampoline_region_asks_for_a_flush() {
        let mut map = CodeMap::with_parts(8, 2, TRAMP_SLOT);
        map.place(0, unit(4, &[(0x1000, 0)], &[], &[]));
        map.place(4, unit(4, &[(0x1010, 4)], &[], &[]));
        map.place(8, unit(4, &[(0x1020, 8)], &[(0x1000, 9)], &[]));
        map.place(12, unit(4, &[(0x1030, 12)], &[(0x1010, 13)], &[]));
        // The first target takes the only slot, the second finds none.
        assert!(map.recycle_segment(0).is_none());
    }

    /// A caller in the recycled segment is a caller no longer, so its site is
    /// forgotten rather than repaired: the entries `sites` holds for a segment
    /// must not outlive its words.
    #[test]
    fn a_recycled_segment_forgets_its_own_branch_sites() {
        let mut map = cache(8, 1);
        map.place(0, unit(4, &[(0x1000, 0)], &[], &[]));
        // A second unit in the same segment branching into the first.
        map.place(4, unit(4, &[(0x1010, 4)], &[(0x1000, 5)], &[]));
        assert_eq!(map.sites[&0x1000].len(), 1);

        map.recycle_segment(0).expect("nothing survives to repair");
        assert!(map.sites.is_empty(), "no site outlived the segment");
        assert!(map.tramps.is_empty(), "no trampoline was needed");
        assert_eq!(map.resident(), 0);
    }

    /// An eviction forgets everything, trampolines included: a caller left
    /// pointing into the region would be the only thing that outlived it.
    #[test]
    fn an_eviction_forgets_addresses_sites_and_trampolines() {
        let mut map = two_segments();
        map.recycle_segment(0).expect("one slot is free");
        let first = map.tramps[&0x1000].at;
        assert!(!map.tramps.is_empty());

        map.evict();
        assert_eq!(map.resident(), 0);
        assert_eq!(map.words(), 0);
        assert_eq!(map.segment_left(), 8);
        assert!(map.sites.is_empty());
        assert!(map.patch_sites.is_empty());
        assert!(map.tramps.is_empty());

        // The region is handed out from its start again.
        refill(&mut map);
        map.recycle_segment(0).expect("one slot is free");
        assert_eq!(map.tramps[&0x1000].at, first);
    }

    /// A stub waiting for an address that then arrives is patched once, and the
    /// patched word is a branch site like any other: it must be repointed when
    /// the address goes away, or the caller jumps into recycled words.
    #[test]
    fn a_patched_stub_is_a_branch_site_for_the_lifetime_of_its_words() {
        let mut map = cache(8, 2);
        // Segment 0's unit waits for `0x2000`, which has no translation yet.
        map.place(0, unit(4, &[(0x1000, 0)], &[], &[(0x2000, 2)]));
        assert_eq!(map.patch_sites[&0x2000].len(), 1);

        // Segment 1 translates it: the stub becomes `b 8`.
        let writes = map.place(8, unit(4, &[(0x2000, 8)], &[], &[]));
        assert_eq!(write_at(&writes, 2), branch_word(8 - 2));
        assert!(map.patch_sites.is_empty());
        assert_eq!(
            map.sites[&0x2000].as_slice(),
            [(2, 0)],
            "the patched stub is a branch site of the segment that holds it"
        );

        // Dropping the target points the stub at a trampoline, not into the
        // words the next incarnation of `0x2000` will use.
        let (_, writes) = map.drop_range(0x2000, 0x2001).expect("a slot is free");
        let tramp = map.tramps[&0x2000].at;
        assert_eq!(write_at(&writes, 2), branch_word(tramp as i64 - 2));
    }

    /// A trampoline slot is a branch into its own body, then the address and
    /// the lookup trap: one word links it, one word un-links it.
    #[test]
    fn a_trampoline_slot_holds_a_branch_and_a_lookup() {
        for target in [0, 0x1000, 0x1234_5678_9abc_def0, u64::MAX - 3] {
            let words = lookup_trampoline(target);
            assert!(
                words.len() <= TRAMP_SLOT,
                "{target:#x}: {} words",
                words.len()
            );
            assert_eq!(words[0], branch_word(1).unwrap());
            assert_eq!(
                *words.last().unwrap(),
                crate::a64::trap(crate::a64::EXIT_LOOKUP)
            );
        }
    }
}
