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

use std::ops::Range;
use std::sync::Arc;

use foldhash::{HashMap, HashMapExt};
use smallvec::{SmallVec, smallvec};

use super::addresses::{Addresses, Dropped};
use super::store::Template;
use crate::a64::{branch_word, lookup_trampoline};

/// The guest page an address is on.
const PAGE: u64 = 0x1000;

/// Words in one cache segment, at most: the cache is recycled this much at a
/// time, so the cost of an overflow is one segment's translations, not all of
/// them.
const SEGMENT_WORDS: usize = 1 << 14;
/// Most segments a cache is split into. Beyond this the lists `recycle` walks
/// per segment cost more than the cache it protects.
const SEGMENTS: usize = 64;
/// Words of re-lookup trampolines, above every segment. A slot is eight words
/// (a branch, `mov_imm` in at most four, the trap), so this holds 65536
/// addresses whose words were taken away while a caller still branched into
/// them — many cache cycles' worth, and an eviction hands them all back.
const TRAMP_WORDS: usize = 1 << 19;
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
    /// What was placed. Shared with the store and every other guest process that
    /// has it, so that the addresses of a unit are in memory once.
    unit: Arc<Template>,
    /// Its first cache word. A later unit that translates one of its addresses
    /// again owns that address, and its words say so: they are outside these.
    at: usize,
}

/// The pages `[first, end)` touches, as page-aligned addresses.
fn page_span(first: u64, end: u64) -> impl Iterator<Item = u64> {
    let first = first / PAGE;
    let last = end.saturating_sub(1) / PAGE;
    (first..=last).map(|page| page * PAGE)
}

/// Whether a unit's bytes `[from, to)` and a range `[start, end)` share a byte.
/// Both half-open, and a unit that only *abuts* the range does not overlap it.
fn overlaps(span: (u64, u64), start: u64, end: u64) -> bool {
    span.0 < end && start < span.1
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
    /// Every guest address that has a translation, and its first word.
    translated: Addresses,
    /// Guest page → the ids of the units whose span touches it: what makes a
    /// range drop take every unit that translated a byte of it.
    ///
    /// Keyed by page rather than by entry address, because a unit is reachable
    /// from every page its bytes cover and not only from the page it was
    /// entered on. A block that starts near the end of one page and continues
    /// into the next translated the bytes of both, and a patch to either has to
    /// drop it; the entry alone says only where it starts. Each page lists the
    /// units whose bytes are on it, so a drop visits the units of the pages its
    /// range names instead of every unit the cache holds.
    pages: HashMap<u64, SmallVec<[u64; 4]>>,
    /// The units the cache holds, by id, each with every address it translated
    /// and the bytes those translations were read from: what makes a drop take
    /// a unit whole.
    placed: HashMap<u64, Placed>,
    /// Id of the next placement. Two placements of one address are told apart
    /// by it, and it never repeats.
    next_unit: u64,
    /// Per segment, the units whose words it holds and the first of those words,
    /// in order: the way back from a faulting host instruction to the guest one.
    /// One outlives its place in the maps, because the words do: a fault in them
    /// still attributes to the guest instruction that formed them.
    origins: Vec<Vec<(usize, Arc<Template>)>>,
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
    patch_sites: HashMap<u64, SmallVec<[(usize, usize); 4]>>,
    /// Per segment, the targets its own lookup stubs wait for: what to prune
    /// [`Self::patch_sites`] by, instead of asking every pending target.
    stub_targets: Vec<Vec<u64>>,
    /// The inverse: `target_ip -> [(branch word, the segment that owns it)]`.
    /// Taking a target's words away means visiting exactly its callers.
    sites: HashMap<u64, SmallVec<[(usize, usize); 4]>>,
    /// Re-lookup trampolines, one per target whose words went away while a
    /// caller still branched into them.
    tramps: HashMap<u64, Tramp>,
    /// Trampoline words handed out, and how many ever were.
    tramp_used: usize,
    tramp_touched: usize,
    /// First word of the trampoline region, and its length.
    tramp_base: usize,
    tramp_limit: usize,
    segment_words: usize,
    /// The segment being filled, and how many of its words are.
    filling: usize,
    used: usize,
    /// Words below this one have held a translation.
    touched: usize,
    /// The words from the cursor on belonged to translations that are gone, and
    /// a vCPU may still stand in one: nothing is placed before [`Self::reuse`].
    retired: Option<Retired>,
}

/// Which words [`CodeMap::reuse`] hands out again.
#[derive(Clone, Copy)]
enum Retired {
    Segment,
    Everything,
}

/// What [`CodeMap::make_room`] took away.
pub(super) struct Taken {
    /// The addresses whose published lookup slot may name those words; `None`
    /// for every one there is.
    pub(super) addresses: Option<Vec<u64>>,
    pub(super) writes: Vec<Write>,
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
    pub(super) fn with_parts(segment_words: usize, segments: usize, tramp: usize) -> Self {
        Self {
            translated: Addresses::default(),
            pages: HashMap::new(),
            placed: HashMap::new(),
            next_unit: 0,
            origins: vec![Vec::new(); segments],
            segment_units: vec![Vec::new(); segments],
            cross_targets: vec![Vec::new(); segments],
            patch_sites: HashMap::new(),
            stub_targets: vec![Vec::new(); segments],
            sites: HashMap::new(),
            tramps: HashMap::new(),
            tramp_used: 0,
            tramp_touched: 0,
            tramp_base: segment_words * segments,
            tramp_limit: tramp,
            segment_words,
            filling: 0,
            used: 0,
            touched: 0,
            retired: None,
        }
    }

    /// Translations the cache holds.
    #[cfg(test)]
    pub(super) fn resident(&self) -> usize {
        self.translated.resident()
    }

    /// Units the cache holds, each counted once however many addresses it has.
    pub(super) fn units(&self) -> usize {
        self.placed.len()
    }

    /// The word the next unit goes to.
    pub(super) fn cursor(&self) -> usize {
        self.filling * self.segment_words + self.used
    }

    /// Words of the cache that ever held something, so that the host has memory
    /// behind them.
    pub(super) fn touched(&self) -> usize {
        self.touched + self.tramp_touched
    }

    /// Heap bytes the maps take, near enough. The units themselves are shared
    /// and count as the store's.
    pub(super) fn footprint(&self) -> usize {
        let placed = self.placed.capacity() * size_of::<(u64, Placed)>();
        let origins: usize = self.origins.iter().map(Vec::capacity).sum();
        self.translated.footprint() + placed + origins * size_of::<(usize, Arc<Template>)>()
    }

    /// First word of the translation of `ip`, if it has one.
    pub(super) fn word_of(&self, ip: u64) -> Option<usize> {
        self.translated.word(ip)
    }

    /// Which addresses of the [`super::addresses::BYTES`] around `ip` are translated.
    pub(super) fn neighbours(&self, ip: u64) -> u64 {
        self.translated.neighbours(ip)
    }

    /// Guest instructions in the unit entered at `ip`, if it is translated.
    pub(super) fn instructions_at(&self, ip: u64) -> Option<usize> {
        let (_, unit) = self.unit_at(self.translated.word(ip)?)?;
        Some(unit.instructions())
    }

    /// The unit whose words `word` is among, and the first of them.
    fn unit_at(&self, word: usize) -> Option<&(usize, Arc<Template>)> {
        let seg = self.origins.get(word / self.segment_words.max(1))?;
        seg.get(seg.partition_point(|&(at, _)| at <= word).checked_sub(1)?)
    }

    /// Guest address of the translation covering `word`.
    pub(super) fn origin(&self, word: usize) -> Option<u64> {
        let (at, unit) = self.unit_at(word)?;
        Some(unit.origin(word - at)?.1)
    }

    /// Guest address whose translation *starts* at `word`: the vCPU standing
    /// there has run none of that instruction yet. `None` mid-instruction.
    pub(super) fn instruction_start(&self, word: usize) -> Option<u64> {
        let (at, unit) = self.unit_at(word)?;
        let (start, ip) = unit.origin(word - at)?;
        (at + start == word).then_some(ip)
    }

    /// Whether `words` fit behind the cursor.
    pub(super) fn fits(&self, words: usize) -> bool {
        self.retired.is_none() && words <= self.segment_words - self.used
    }

    /// Move the cursor to words that `words` of them fit in, taking away what
    /// was translated there. `None` when the cache is too small for that.
    ///
    /// The words stay as they are until [`Self::reuse`], unless none of them
    /// ever held anything: then they [fit](Self::fits) at once.
    pub(super) fn make_room(&mut self, words: usize) -> Option<Taken> {
        if words > self.segment_words {
            return None;
        }
        // Recycling is only worth it when a segment holds two of these units:
        // with one nearly a segment long, every new unit recycles the one before
        // it, nothing stays translated, and the guest pays for a full
        // translation at every entry — measured at 40 s against 0.3 s for
        // `cpp_threads` with a two-unit cache. Dropping everything at least
        // keeps two units alive.
        if words * 2 <= self.segment_words {
            let next = (self.filling + 1) % self.segment_units.len();
            if let Some((addresses, writes)) = self.retire_segment(next) {
                return Some(Taken {
                    addresses: Some(addresses),
                    writes,
                });
            }
            // Every trampoline is in use: the cache cannot be repaired one
            // address at a time, so drop it whole rather than leave a branch
            // pointing into words that are about to be reused.
        }
        self.retire_all();
        Some(Taken {
            addresses: None,
            writes: Vec::new(),
        })
    }

    /// Whether the words at the cursor wait for [`Self::reuse`].
    pub(super) fn is_retired(&self) -> bool {
        self.retired.is_some()
    }

    /// The words [`Self::reuse`] would hand out that ever held something.
    pub(super) fn retired_words(&self) -> [Range<usize>; 2] {
        let tramps = self.tramp_base..self.tramp_base + self.tramp_touched;
        let segment = self.filling * self.segment_words;
        match self.retired {
            Some(Retired::Segment) => [segment..segment + self.segment_words, 0..0],
            Some(Retired::Everything) => [0..self.touched, tramps],
            None => [0..0, 0..0],
        }
    }

    /// No vCPU stands in the retired words any more: they are free.
    pub(super) fn reuse(&mut self) {
        match self.retired.take() {
            Some(Retired::Segment) => self.origins[self.filling].clear(),
            Some(Retired::Everything) => self.origins.iter_mut().for_each(Vec::clear),
            None => {}
        }
    }

    /// Record `unit` as placed at `at`, and patch every stub and trampoline that
    /// was waiting for one of its addresses.
    pub(super) fn insert(&mut self, at: usize, unit: &Arc<Template>) -> Vec<Write> {
        let seg = (at / self.segment_words).min(self.segment_units.len() - 1);
        let id = self.next_unit;
        self.next_unit = self.next_unit.saturating_add(1);
        let mut writes = Vec::new();
        let end = at + unit.code().len();
        (self.filling, self.used) = (seg, end - seg * self.segment_words);
        self.touched = self.touched.max(end);
        for (target, stub) in unit.stubs(at) {
            // The unit was emitted without asking what this cache holds.
            if let Some(word) = self.translated.word(target)
                && let Some(branch) = branch_word(word as i64 - stub as i64)
            {
                writes.push(Write::word(stub, branch));
                self.sites.entry(target).or_default().push((stub, seg));
                self.cross_targets[seg].push(target);
                continue;
            }
            self.stub_targets[seg].push(target);
            self.translated.set_awaited(target);
            self.patch_sites
                .entry(target)
                .or_default()
                .push((stub, seg));
        }
        let mut awaited: SmallVec<[(u64, usize); 8]> = SmallVec::new();
        self.translated
            .place(unit.entries(at), |ip, word| awaited.push((ip, word)));
        for (ip, word) in awaited {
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
        self.origins[seg].push((at, Arc::clone(unit)));
        let placed = Placed {
            unit: Arc::clone(unit),
            at,
        };
        self.placed.insert(id, placed);
        self.segment_units[seg].push(id);
        let (first, end) = unit.span();
        for page in page_span(first, end) {
            self.pages.entry(page).or_default().push(id);
        }
        writes
    }

    /// Take every unit that translated one of the bytes of `[addr, end)` out of
    /// the maps, pointing every surviving branch into them at a trampoline, or
    /// at the live translation of an address that also has one elsewhere.
    ///
    /// Returns the addresses whose published lookup slot may name those words.
    ///
    /// `None` when the trampoline region is full: the caller falls back to
    /// [`Self::retire_all`], which cannot be wrong, only expensive.
    pub(super) fn drop_range(&mut self, addr: u64, end: u64) -> Option<(Vec<u64>, Vec<Write>)> {
        let mut moved = Vec::new();
        let dropped = self.drop_translations(addr, end, &mut moved);
        self.repair(dropped, moved)
    }

    /// Take the branches into the units just dropped off their words: `dropped`
    /// has no translation now, and `moved` was translated again by a later unit,
    /// which may have gone with them. Returns both, in address order.
    ///
    /// `None` as [`Self::drop_range`].
    fn repair(
        &mut self,
        mut dropped: Vec<u64>,
        mut moved: Vec<u64>,
    ) -> Option<(Vec<u64>, Vec<Write>)> {
        let mut writes = Vec::new();
        for &ip in &dropped {
            writes.extend(self.orphan(ip)?);
        }
        moved.sort_unstable();
        moved.dedup();
        moved.retain(|&ip| self.translated.word(ip).is_some());
        for &ip in &moved {
            writes.extend(self.relink(ip)?);
        }
        dropped.extend(moved);
        dropped.sort_unstable();
        Some((dropped, writes))
    }

    /// Take every unit that translated one of the bytes of `[start, end)` out
    /// of the maps, and return the addresses whose translation went.
    ///
    /// Overlap, not the address in the range: a unit is keyed by the address it
    /// was entered at but holds the words of its entire body, and its body was
    /// read from bytes that begin before its entries and end after them. So a
    /// unit that starts on an earlier page and continues into `[start, end)`
    /// goes too — otherwise the addresses outside the range keep running the
    /// words compiled from bytes the guest has replaced. V8 rewrites a
    /// function's bytes, flushes the range of the new bytes, and every address
    /// outside the flush but inside a unit it shared keeps running the old ones.
    ///
    /// The units go whole, and the words stay in the cache: only
    /// [`Self::reuse`] hands words back, so until
    /// then a fault in a word of a dropped unit must still name the guest
    /// instruction it formed — which is why the `origins` entries stay too.
    fn drop_translations(&mut self, start: u64, end: u64, moved: &mut Vec<u64>) -> Vec<u64> {
        if start >= end {
            return Vec::new();
        }
        let mut units: SmallVec<[u64; 8]> = SmallVec::new();
        let first = start / PAGE;
        let last = end.saturating_sub(1) / PAGE;
        // Two ways to find what overlaps, and the cheaper one wins: the units of
        // the pages the range names, or a pass over every unit the cache holds.
        // A `FlushInstructionCache(0, 0)`-shaped range names more pages than any
        // cache has units.
        if last.saturating_sub(first) >= self.placed.len() as u64 {
            units.extend(
                self.placed
                    .iter()
                    .filter(|(_, placed)| overlaps(placed.unit.span(), start, end))
                    .map(|(&id, _)| id),
            );
        } else {
            for page in page_span(start, end) {
                let Some(ids) = self.pages.get(&page) else {
                    continue;
                };
                // A page's list is a superset: a unit registered on it may have
                // no bytes inside the range at all, and dropping it would be a
                // re-translation nobody asked for.
                units.extend(ids.iter().copied().filter(|id| {
                    self.placed
                        .get(id)
                        .is_some_and(|placed| overlaps(placed.unit.span(), start, end))
                }));
            }
        }
        units.sort_unstable();
        units.dedup();
        let mut dropped = Vec::new();
        for id in units {
            dropped.extend(self.drop_unit(id, moved));
        }
        dropped.sort_unstable();
        dropped
    }

    /// Take every address the placement `id` still owns out of the maps, and the
    /// placement out of the page index with them.
    ///
    /// An address a later placement owns is left to it: the unit whose words
    /// went may not take down the translation that replaced it. It is added to
    /// `moved`, because a branch or a lookup slot made before that placement
    /// still names these words.
    fn drop_unit(&mut self, id: u64, moved: &mut Vec<u64>) -> Vec<u64> {
        let Some(Placed { unit, at }) = self.placed.remove(&id) else {
            return Vec::new();
        };
        let (first, end) = unit.span();
        for page in page_span(first, end) {
            let empty = match self.pages.get_mut(&page) {
                Some(ids) => {
                    ids.retain(|&mut unit| unit != id);
                    ids.is_empty()
                }
                None => false,
            };
            if empty {
                self.pages.remove(&page);
            }
        }
        let mut dropped = Vec::with_capacity(unit.instructions());
        let ips = unit.entries(at).map(|(ip, _)| ip);
        self.translated
            .drop_unit(ips, at..at + unit.code().len(), |ip, what| match what {
                Dropped::Gone => dropped.push(ip),
                Dropped::Moved => moved.push(ip),
            });
        dropped
    }

    /// Take away what segment `next` holds, pointing every surviving branch into
    /// it at a trampoline, and move the cursor there.
    ///
    /// `None` as [`Self::drop_range`].
    fn retire_segment(&mut self, next: usize) -> Option<(Vec<u64>, Vec<Write>)> {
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
        let mut moved = Vec::new();
        for id in ids {
            recycled.extend(self.drop_unit(id, &mut moved));
        }
        let (recycled, writes) = self.repair(recycled, moved)?;
        // A stub whose segment is gone can never be patched: its caller went
        // with it.
        for target in std::mem::take(&mut self.stub_targets[next]) {
            let mut empty = false;
            if let Some(list) = self.patch_sites.get_mut(&target) {
                list.retain(|&mut (_, seg)| seg != next);
                empty = list.is_empty();
            }
            if empty {
                self.patch_sites.remove(&target);
                if self.tramps.get(&target).is_none_or(|tramp| tramp.linked) {
                    self.translated.clear_awaited(target);
                }
            }
        }
        (self.filling, self.used) = (next, 0);
        self.retired = (!self.origins[next].is_empty()).then_some(Retired::Segment);
        Some((recycled, writes))
    }

    /// Take every translation away and rewind the cache.
    pub(super) fn retire_all(&mut self) {
        self.translated.clear();
        self.pages.clear();
        self.placed.clear();
        self.next_unit = 0;
        for list in &mut self.segment_units {
            list.clear();
        }
        for list in &mut self.cross_targets {
            list.clear();
        }
        self.patch_sites.clear();
        for list in &mut self.stub_targets {
            list.clear();
        }
        self.sites.clear();
        self.tramps.clear();
        self.tramp_used = 0;
        (self.filling, self.used) = (0, 0);
        if self.origins.iter().any(|list| !list.is_empty()) {
            self.retired = Some(Retired::Everything);
        }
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
            self.translated.set_awaited(ip);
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

    /// Point every direct branch into `ip`, and its trampoline, at the words of
    /// its live translation: some were linked to an older placement whose words
    /// are being reused. `None` when a branch cannot reach.
    fn relink(&mut self, ip: u64) -> Option<Vec<Write>> {
        let word = self.translated.word(ip)?;
        let mut writes = Vec::new();
        if let Some(sites) = self.sites.get(&ip) {
            for &(site, _) in sites {
                writes.push(Write::word(site, branch_word(word as i64 - site as i64)?));
            }
        }
        if let Some(tramp) = self.tramps.get_mut(&ip)
            && tramp.linked
        {
            writes.push(Write::word(
                tramp.at,
                branch_word(word as i64 - tramp.at as i64)?,
            ));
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
        self.tramp_touched = self.tramp_touched.max(self.tramp_used);
        let words = lookup_trampoline(ip);
        debug_assert!(words.len() <= TRAMP_SLOT, "trampoline overruns its slot");
        self.tramps.insert(ip, Tramp { at, linked: false });
        self.translated.set_awaited(ip);
        Some((at, Some(Write { at, words })))
    }
}

/// A range drop returns the addresses whose translation went, so the caller can
/// clear their lookup slots.
///
/// The words the translations occupy stay in the cache (they are named by
/// `origins` and by the shadow stack, and the code cache only ever grows until
/// it is recycled); a range drop only takes the route back to them away, and
/// the next lookup re-reads the guest's bytes and translates again.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::a64::Unit;

    impl CodeMap {
        /// Place a unit given with the words it has at `at`, whose
        /// `cross_sites` are branches that were linked before.
        fn place(&mut self, at: usize, unit: Unit) -> Vec<Write> {
            let seg = at / self.segment_words;
            for &(target, site) in &unit.cross_sites {
                self.sites.entry(target).or_default().push((site, seg));
                self.cross_targets[seg].push(target);
            }
            self.insert(at, &Arc::new(Template::at(at, unit)))
        }

        fn words(&self) -> usize {
            self.cursor()
        }

        /// The segment [`Self::make_room`] takes next.
        fn recycling(&self) -> usize {
            (self.filling + 1) % self.segment_units.len()
        }

        /// Take segment `next` away and hand its words out again.
        fn recycle_segment(&mut self, next: usize) -> Option<(Vec<u64>, Vec<Write>)> {
            let taken = self.retire_segment(next);
            self.reuse();
            taken
        }

        fn evict(&mut self) {
            self.retire_all();
            self.reuse();
        }
    }

    /// A cache of `segments` segments of `segment_words` words, eight
    /// trampoline slots above them.
    fn cache(segment_words: usize, segments: usize) -> CodeMap {
        CodeMap::with_parts(segment_words, segments, 8 * TRAMP_SLOT)
    }

    /// A unit of `words` words holding `entries`, branching straight into
    /// `sites`, with a lookup stub waiting for `stubs`.
    ///
    /// Its span is its entries widened by a byte each, which is the shape of a
    /// unit whose instructions are one byte long; [`spanning`] says otherwise.
    fn unit(
        words: usize,
        entries: &[(u64, usize)],
        sites: &[(u64, usize)],
        stubs: &[(u64, usize)],
    ) -> Unit {
        let span = match (entries.first(), entries.last()) {
            (Some(&(first, _)), Some(&(last, _))) => (first, last + 1),
            _ => (0, 0),
        };
        Unit {
            code: vec![0; words],
            entries: entries.to_vec(),
            span,
            cross_sites: sites.iter().copied().collect(),
            patch_sites: stubs.iter().copied().collect(),
            ..Unit::default()
        }
    }

    /// The same unit, translated from a different span of guest bytes: what an
    /// instruction longer than a byte, or one that straddles a page, looks like.
    fn spanning(mut unit: Unit, span: (u64, u64)) -> Unit {
        unit.span = span;
        unit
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
        // The page index is a mirror of the map, not a hint: a stale unit left
        // in it would make a later drop drop a translation that is already gone.
        assert_eq!(
            map.pages[&0x1000].as_slice(),
            [0],
            "the two units the range named left the page, the survivor stayed"
        );
        assert_eq!(
            map.pages[&0x2000].as_slice(),
            [3],
            "the other page is its own"
        );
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

    /// A unit that starts near the end of one page and continues onto the next
    /// is dropped by a change to either page.
    ///
    /// Its entry is on the first page, so an index of entry addresses finds
    /// nothing on the second — and the words compiled from the second page's
    /// bytes stay reachable at the entry, running bytes the guest has replaced.
    #[test]
    fn a_range_drop_takes_a_unit_that_spans_into_it() {
        let mut map = cache(8, 2);
        // One entry, at `0x1ff8`, whose instruction runs into page `0x2000`.
        map.place(
            0,
            spanning(unit(4, &[(0x1ff8, 0)], &[], &[]), (0x1ff8, 0x2003)),
        );
        // A neighbour wholly on the second page, and one on the first.
        map.place(4, unit(4, &[(0x2010, 4)], &[], &[]));
        map.place(8, unit(4, &[(0x1000, 8)], &[], &[]));

        let (dropped, _) = map
            .drop_range(0x2001, 0x2002)
            .expect("nothing branches into the range");
        assert_eq!(
            dropped,
            [0x1ff8],
            "the straddling unit goes, though no entry of it was in the range"
        );
        assert_eq!(
            map.word_of(0x2010),
            Some(4),
            "the page's other unit does not overlap the range"
        );
        assert_eq!(
            map.word_of(0x1000),
            Some(8),
            "the earlier page is untouched"
        );
        assert_eq!(
            map.pages[&0x1000].as_slice(),
            [2],
            "the span left the first page"
        );
        assert_eq!(map.pages[&0x2000].as_slice(), [1], "and the second");
    }

    /// Every page a unit spans reaches it, not just the first and the last: a
    /// unit long enough to cover three pages is one drop away from the middle.
    #[test]
    fn a_unit_is_reachable_from_every_page_it_spans() {
        let mut map = cache(8, 2);
        map.place(
            0,
            spanning(unit(4, &[(0x1ff0, 0)], &[], &[]), (0x1ff0, 0x3010)),
        );
        assert_eq!(map.pages[&0x1000].as_slice(), [0]);
        assert_eq!(map.pages[&0x2000].as_slice(), [0]);
        assert_eq!(map.pages[&0x3000].as_slice(), [0]);

        let (dropped, _) = map
            .drop_range(0x2800, 0x2801)
            .expect("nothing branches into the range");
        assert_eq!(dropped, [0x1ff0], "the middle page reaches the unit");
        assert!(map.pages.is_empty(), "and all three pages forget it");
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

    /// An address translated again *without* a drop — a new unit that runs
    /// through it — is owned by the newer placement, but a caller compiled
    /// against the old words still branches into them. Recycling the old
    /// segment reuses those words, so the caller has to follow the address to
    /// its live translation.
    #[test]
    fn recycling_moves_a_caller_of_an_address_placed_again_elsewhere() {
        let mut map = cache(8, 3);
        map.place(0, unit(4, &[(0x1000, 0)], &[], &[]));
        // Segment 1: a caller whose word 9 branches into `0x1000` at word 0.
        map.place(8, unit(4, &[(0x2000, 8)], &[(0x1000, 9)], &[]));
        // Segment 2: a unit entered earlier runs through `0x1000` again.
        map.place(16, unit(4, &[(0x0ff0, 16), (0x1000, 17)], &[], &[]));
        assert_eq!(map.word_of(0x1000), Some(17));

        let (_, writes) = map.recycle_segment(0).expect("a slot is free");
        assert_eq!(
            write_at(&writes, 9),
            branch_word(17 - 9),
            "the caller follows the address out of the recycled words"
        );
        assert_eq!(map.word_of(0x1000), Some(17), "the live translation stays");
    }

    /// A range drop that takes the older of two units through one address: a
    /// caller linked to it moves to the newer one, whose bytes did not change.
    #[test]
    fn dropping_a_range_moves_a_caller_of_an_address_placed_again() {
        let mut map = cache(8, 3);
        // `0x1000` runs on into the page that changes.
        let older = unit(4, &[(0x1000, 0), (0x2000, 2)], &[], &[]);
        map.place(0, older);
        map.place(8, unit(4, &[(0x5000, 8)], &[(0x1000, 9)], &[]));
        map.place(16, unit(4, &[(0x1000, 16)], &[], &[]));

        let (gone, writes) = map.drop_range(0x2000, 0x2001).expect("no trampoline");
        assert_eq!(gone, [0x1000, 0x2000], "both lookup slots may be stale");
        assert_eq!(write_at(&writes, 9), branch_word(16 - 9));
        assert_eq!(map.word_of(0x1000), Some(16));
        assert_eq!(map.word_of(0x2000), None);
        assert!(map.tramps.is_empty());
    }

    /// Both units through one address in the recycled segment: the address is
    /// gone, which is not a reason to give the whole cache up.
    #[test]
    fn recycling_both_units_through_an_address_is_a_plain_drop() {
        let mut map = cache(8, 2);
        map.place(0, unit(4, &[(0x1000, 0)], &[], &[]));
        map.place(4, unit(4, &[(0x0ff0, 4), (0x1000, 5)], &[], &[]));
        map.place(8, unit(4, &[(0x5000, 8)], &[(0x1000, 9)], &[]));
        let (gone, writes) = map.recycle_segment(0).expect("one trampoline is enough");
        assert_eq!(gone, [0x0ff0, 0x1000]);
        let tramp = map.tramps[&0x1000].at;
        assert_eq!(write_at(&writes, 9), branch_word(tramp as i64 - 9));
        assert_eq!(map.word_of(0x1000), None);
    }

    /// A unit from the store does not know this cache, so a stub whose target
    /// is already here is linked when the unit is placed, and unlinked with it.
    #[test]
    fn placing_a_unit_links_a_stub_whose_target_is_translated() {
        let mut map = cache(8, 2);
        map.place(0, unit(4, &[(0x2000, 0)], &[], &[]));
        let writes = map.place(8, unit(4, &[(0x1000, 8)], &[], &[(0x2000, 10)]));
        assert_eq!(write_at(&writes, 10), branch_word(-10));
        assert!(map.patch_sites.is_empty());
        let (_, writes) = map.recycle_segment(0).expect("a slot is free");
        let tramp = map.tramps[&0x2000].at;
        assert_eq!(write_at(&writes, 10), branch_word(tramp as i64 - 10));
    }

    /// A unit that fills its segment to the last word leaves the cursor on the
    /// first word of the next segment. On the second lap that segment still
    /// holds live code: it is the one to recycle, not free space to write over.
    #[test]
    fn an_exactly_filled_segment_does_not_run_into_live_code() {
        let mut map = cache(4, 2);
        map.place(0, unit(4, &[(0x1000, 0)], &[], &[]));
        // The first lap flows into the empty segment 1.
        assert!(!map.fits(1));
        let taken = map.make_room(2).expect("large enough");
        assert_eq!(taken.addresses, Some(Vec::new()));
        assert!(map.fits(4), "nothing was there, so nothing to wait for");
        map.place(4, unit(4, &[(0x2000, 4)], &[], &[]));
        assert!(!map.fits(1));
        assert_eq!(map.recycling(), 0);
        map.recycle_segment(0).expect("a slot is free");
        // Segment 0 filled exactly again: segment 1 is still `0x2000`'s.
        map.place(0, unit(4, &[(0x3000, 0)], &[], &[]));
        assert!(!map.fits(1), "segment 1 holds live words");
        assert_eq!(map.recycling(), 1, "and it is the one to recycle");
        map.recycle_segment(1).expect("a slot is free");
        assert_eq!(map.word_of(0x2000), None);
        assert!(map.fits(4));
        assert_eq!(map.words(), 4);
    }

    /// The page index must mirror the map through a drop that names nothing, a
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
        assert_eq!(map.pages[&0x1000].len(), 3);
        assert_eq!(map.pages[&0x2000].len(), 1);

        // A drop that names nothing changes nothing.
        let none = map.drop_translations(0x5000, 0x6000, &mut Vec::new());
        assert!(none.is_empty());
        assert_eq!(map.pages[&0x1000].len(), 3);

        // Re-translating a dropped address puts it back in both, and the index
        // names the placement that owns it now.
        map.drop_translations(0x1000, 0x1010, &mut Vec::new());
        assert_eq!(
            map.pages[&0x1000].as_slice(),
            [1, 2],
            "id 0 went with the drop"
        );
        map.place(16, unit(4, &[(0x1000, 16)], &[], &[]));
        assert_eq!(
            map.pages[&0x1000].as_slice(),
            [1, 2, 4],
            "a fresh id, at the new word"
        );
        assert_eq!(map.resident(), 4);

        // A drop of everything leaves the index empty and the words — with the
        // `origins` entries that name them — where they are: only a recycle or
        // an evict hands words back.
        let all = map.drop_translations(0, u64::MAX, &mut Vec::new());
        assert_eq!(all.len(), 4);
        assert!(map.translated.is_empty(), "nor a chunk of addresses");
        assert!(map.pages.is_empty());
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

    /// A kick inside an instruction's words must not read as its start: the
    /// re-entry that start allows would run the part that already ran again.
    #[test]
    fn instruction_start_is_only_the_first_word() {
        let mut map = cache(8, 1);
        map.place(0, unit(5, &[(0x1000, 0), (0x1001, 3)], &[], &[]));
        assert_eq!(map.instruction_start(0), Some(0x1000));
        assert_eq!(map.instruction_start(1), None, "inside 0x1000");
        assert_eq!(map.instruction_start(2), None, "inside 0x1000");
        assert_eq!(map.instruction_start(3), Some(0x1001));
        assert_eq!(map.instruction_start(4), None, "inside 0x1001");
        assert_eq!(map.origin(4), Some(0x1001), "origin still names it");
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
        assert!(map.fits(8) && !map.fits(9));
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
