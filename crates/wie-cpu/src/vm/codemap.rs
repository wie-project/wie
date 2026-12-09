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
    /// Per-segment `(cache word, guest address)` sorted by word: the way back
    /// from a faulting host instruction to the guest one.
    origins: Vec<Vec<(usize, u64)>>,
    /// Per segment, the guest addresses its units hold. A segment's list is what
    /// `recycle` walks: an address left in it would drop the live translation of
    /// the next incarnation of that address.
    segment: Vec<Vec<u64>>,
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
            origins: vec![Vec::new(); segments],
            segment: vec![Vec::new(); segments],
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
        if self.words / self.segment_words >= self.segment.len() {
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
        let filling = (self.words / self.segment_words).min(self.segment.len() - 1);
        (filling + 1) % self.segment.len()
    }

    /// Record `unit` as placed at `at`, and patch every stub and trampoline that
    /// was waiting for one of its addresses.
    pub(super) fn place(&mut self, at: usize, unit: Unit) -> Vec<Write> {
        let len = unit.entries.len();
        let seg = (at / self.segment_words).min(self.segment.len() - 1);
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
        for (ip, word) in unit.entries {
            self.translated.insert(ip, (word, len));
            self.ips.insert(ip);
            self.segment[seg].push(ip);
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
        writes
    }

    /// Take the translations of `[addr, end)` out of the maps, pointing every
    /// surviving branch into them at a trampoline.
    ///
    /// `None` when the trampoline region is full: the engine falls back to
    /// [`Self::evict`], which cannot be wrong, only expensive.
    pub(super) fn drop_range(&mut self, addr: u64, end: u64) -> Option<(Vec<u64>, Vec<Write>)> {
        let dropped: Vec<u64> = self.ips.range(addr..end).copied().collect();
        let mut writes = Vec::new();
        for &ip in &dropped {
            writes.extend(self.orphan(ip)?);
        }
        drop_translations(
            &mut self.translated,
            &mut self.ips,
            &mut self.origins,
            &mut self.segment,
            addr,
            end,
        );
        Some((dropped, writes))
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
        let recycled = std::mem::take(&mut self.segment[next]);
        let mut writes = Vec::new();
        for &ip in &recycled {
            self.translated.remove(&ip);
            self.ips.remove(&ip);
            writes.extend(self.orphan(ip)?);
        }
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
        for list in &mut self.origins {
            list.clear();
        }
        for list in &mut self.segment {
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
pub(super) fn drop_translations(
    translated: &mut AHashMap<u64, (usize, usize)>,
    ips: &mut BTreeSet<u64>,
    origins: &mut [Vec<(usize, u64)>],
    segment: &mut [Vec<u64>],
    start: u64,
    end: u64,
) -> Vec<u64> {
    // The sorted index is the whole point: the range is found in `log n` and
    // only what it names is touched, where filtering the map's keys walked every
    // translation in the cache on every page flush.
    let dropped: Vec<u64> = ips.range(start..end).copied().collect();
    for &ip in &dropped {
        translated.remove(&ip);
        ips.remove(&ip);
    }
    // An instruction that emits no words leaves its address on the word the
    // next one owns, so only origins whose owning address is in `[start, end)`
    // are dropped.
    for list in origins.iter_mut() {
        list.retain(|&(_, ip)| !(start..end).contains(&ip));
    }
    // A segment's list is what `recycle` walks: an address left in it would drop
    // the live translation of the next incarnation of that address.
    for list in segment.iter_mut() {
        list.retain(|ip| !(start..end).contains(ip));
    }
    dropped
}

#[cfg(test)]
mod tests {
    use super::*;

    type Translated = AHashMap<u64, (usize, usize)>;
    type Ips = BTreeSet<u64>;
    type Origins = Vec<Vec<(usize, u64)>>;

    /// `units` translated, two words each, alternating between two segments —
    /// the shape `host_address` builds.
    fn fixture(units: &[u64]) -> (Translated, Ips, Origins, Vec<Vec<u64>>) {
        let mut translated = Translated::new();
        let mut ips = Ips::new();
        let mut origins = vec![Vec::new(), Vec::new()];
        let mut segment = vec![Vec::new(), Vec::new()];
        for (index, &ip) in units.iter().enumerate() {
            let word = index * 2;
            translated.insert(ip, (word, 1));
            ips.insert(ip);
            origins[index % 2].push((word, ip));
            segment[index % 2].push(ip);
        }
        (translated, ips, origins, segment)
    }

    fn origin_at(origins: &Origins, word: usize) -> Option<u64> {
        origins
            .iter()
            .flat_map(|seg| seg.iter())
            .find(|&&(w, _)| w == word)
            .map(|&(_, ip)| ip)
    }

    /// The flush a patched function needs: the entry points the range names are
    /// gone, and everything outside it still translates for free.
    #[test]
    fn dropping_a_range_keeps_what_is_outside_it() {
        let (mut translated, mut ips, mut origins, mut segment) =
            fixture(&[0x1000, 0x1010, 0x1020, 0x2000]);
        let mut dropped = drop_translations(
            &mut translated,
            &mut ips,
            &mut origins,
            &mut segment,
            0x1010,
            0x1030,
        );
        dropped.sort_unstable();
        assert_eq!(dropped, [0x1010, 0x1020]);
        assert_eq!(translated.len(), 2);
        // The range index is a mirror of the map, not a hint: a stale address
        // left in it would make a later drop remove nothing and report a
        // translation that is gone.
        assert_eq!(ips.iter().copied().collect::<Vec<u64>>(), [0x1000, 0x2000]);
        assert!(translated.contains_key(&0x1000));
        assert!(translated.contains_key(&0x2000));
        // The words themselves stay in the cache, so their `origins` entries are
        // the only route back from a fault address: a dropped one must not
        // resolve to a guest instruction the engine no longer holds.
        assert_eq!(origin_at(&origins, 2), None);
        assert_eq!(origin_at(&origins, 4), None);
        assert_eq!(origin_at(&origins, 0), Some(0x1000));
        assert_eq!(origin_at(&origins, 6), Some(0x2000));
        // `recycle` walks these lists: an address left in one would drop the
        // *live* translation of the next incarnation of that address.
        assert_eq!(segment, [vec![0x1000], vec![0x2000]]);
    }

    /// An instruction that emits no words leaves its address on the word the
    /// next one owns, so dropping it must not take the survivor's origin.
    #[test]
    fn a_shared_word_keeps_the_origin_of_the_address_that_owns_it() {
        let mut translated = Translated::new();
        translated.insert(0x1000, (0, 2));
        translated.insert(0x1001, (0, 1));
        let mut ips = Ips::from([0x1000, 0x1001]);
        let mut origins = vec![vec![(0, 0x1001)]];
        let mut segment = vec![vec![0x1000, 0x1001]];
        let dropped = drop_translations(
            &mut translated,
            &mut ips,
            &mut origins,
            &mut segment,
            0x1000,
            0x1001,
        );
        // Half-open, so the address at `end` is not in the drop.
        assert_eq!(dropped, [0x1000]);
        assert_eq!(origin_at(&origins, 0), Some(0x1001));
        assert_eq!(segment, [vec![0x1001]]);
        assert_eq!(ips.iter().copied().collect::<Vec<u64>>(), [0x1001]);
    }

    /// The sorted index must mirror the map through a drop that names nothing, a
    /// drop that names everything, and a re-translation of a dropped address.
    /// `evict` and `recycle` shift the same two containers, so a divergence here
    /// is a translation that survives a flush — or a live one the index forgets,
    /// which would leave its published lookup slot pointing at code the engine
    /// still holds but no longer routes to.
    #[test]
    fn the_range_index_mirrors_the_map_through_drops_and_reinserts() {
        let (mut translated, mut ips, mut origins, mut segment) =
            fixture(&[0x1000, 0x1010, 0x1020, 0x2000]);
        assert_eq!(ips.len(), translated.len());

        // A drop that names nothing changes nothing.
        let none = drop_translations(
            &mut translated,
            &mut ips,
            &mut origins,
            &mut segment,
            0x5000,
            0x6000,
        );
        assert!(none.is_empty());
        assert_eq!(ips.len(), translated.len());

        // Re-translating a dropped address puts it back in both, at its new word.
        drop_translations(
            &mut translated,
            &mut ips,
            &mut origins,
            &mut segment,
            0x1000,
            0x1010,
        );
        translated.insert(0x1000, (8, 1));
        ips.insert(0x1000);
        assert_eq!(
            ips.iter().copied().collect::<Vec<u64>>(),
            [0x1000, 0x1010, 0x1020, 0x2000]
        );

        // A drop of everything leaves both empty, and the surviving lists with
        // nothing to walk.
        let all = drop_translations(
            &mut translated,
            &mut ips,
            &mut origins,
            &mut segment,
            0,
            u64::MAX,
        );
        assert_eq!(all.len(), 4);
        assert!(translated.is_empty());
        assert!(ips.is_empty());
        assert!(origins.iter().all(Vec::is_empty));
        assert!(segment.iter().all(Vec::is_empty));
    }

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
