//! The code cache of one guest process: the words its vCPUs run, the lookup
//! table they jump through, and the [`CodeMap`] that says what is where.
//!
//! Every vCPU of the process runs the same words, so a guest thread finds what
//! another one translated. Three things follow, and this module holds all three.
//!
//! # Who takes a translation away
//!
//! The thread that changed the guest's bytes, itself, under the lock: the map
//! entry, the direct branches into the unit and its table slots go at once.
//! What it cannot reach is a vCPU that is running: that one may stand in the
//! unit, or have its address on the shadow stack. So a drop that took a unit
//! away moves [`CodeCache::generation`], and the caller kicks the other vCPUs
//! and waits until each has left the guest or entered it again at the new
//! generation (`Vm::wait_code_drop`), its shadow pairs voided.
//!
//! # When a unit is too old to place
//!
//! A unit is translated from copies of guest pages, without the lock. A drop
//! that comes between the copies and [`CodeCache::place`] finds nothing to take
//! away, so it leaves its range in a log, and a unit that overlaps a range
//! logged since its copies were begun is refused.
//!
//! # When words are used again
//!
//! A kicked vCPU that stands inside the lowering of a guest instruction goes on
//! in the same words, dropped or not, because running half an instruction twice
//! is wrong. So the words of a dropped unit stay as they are until the cache
//! needs them. Then they are *retired* at a new generation, and handed out only
//! when no vCPU can still have an address from before it: each one says with
//! [`CodeCache::hold`] at which generation it last entered guest code by a
//! lookup, and says [`CodeCache::release`] when it has left for good.
//!
//! # Why free words are zero
//!
//! A core may have fetched words before they were written, and run what it
//! fetched: only a synchronisation of its own, such as an exception, makes it
//! look again. Zero is an undefined instruction. So a vCPU that is too early
//! stops before it ran anything, and the engine sends it back to the same place
//! (`VmCpu::fetched_too_early`). That is also why a unit is made fetchable after
//! the lock is released, and not under it. Retired words are therefore cleared, and wait
//! once more for every vCPU to have synchronised, before they are free.

#![expect(
    unsafe_code,
    reason = "the words and the table are memory the guest reads"
)]

use std::arch::asm;
use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

use super::addresses::BYTES;
use super::codemap::{CodeMap, Write};
use super::hv::SLOTS;
use super::store::Template;
use crate::a64::{TABLE_BITS, table_slot};
use crate::lock::{read_unpoisoned, write_unpoisoned};
use crate::mem::PAGE_SIZE;

/// Ranges the log keeps. A unit that took so long to translate that more were
/// logged since is translated again.
const LOG: usize = 256;
/// Bits of the filter of pages that may hold translated code: 128 KiB, for the
/// tens of thousands of code pages of a large program.
const FILTER_BITS: u32 = 20;
/// The tag of an empty slot. No user-mode code is there.
const EMPTY: u64 = u64::MAX;
/// [`CodeCache::hold`] of a vCPU that has no address in the cache.
const NOWHERE: u64 = u64::MAX;

/// Where [`CodeCache::place`] put a unit.
pub(super) enum Place {
    /// The host address of the guest address it was asked for.
    At(u64),
    /// The guest's bytes may have changed since they were read.
    Stale,
    /// The words it would go to were retired at this generation: wait until
    /// every vCPU has left them, [`CodeCache::reuse`] them and ask again.
    Retired(u64),
    /// It is larger than the cache.
    TooLarge,
}

struct State {
    map: CodeMap,
    /// `(change, first, end)` of the guest ranges whose bytes may have changed.
    log: VecDeque<(u64, u64, u64)>,
    /// The generation the words at the cursor were retired at.
    retired_at: u64,
    /// Those words are zero already ([`CodeCache::reuse`]).
    cleared: bool,
}

pub(super) struct CodeCache {
    state: RwLock<State>,
    /// The first word, as the host and as the guest addresses it.
    words: *mut u32,
    base: u64,
    capacity: usize,
    table: *mut [u64; 2],
    /// Moves when a unit is taken away. A vCPU compares it before it runs guest
    /// code ([`super::hv::Vm::resume`]).
    generation: AtomicU64,
    /// Moves with every range logged.
    changes: AtomicU64,
    /// The generation words were last retired at.
    retired: AtomicU64,
    /// Per vCPU slot, the generation its oldest address in the cache is from.
    holds: [AtomicU64; SLOTS as usize],
    /// Hashed page addresses, set before the page is read for a translation and
    /// never cleared.
    pages: Box<[AtomicU64]>,
}

// SAFETY: `words` and `table` point into memory the owner keeps mapped for as
// long as the cache lives. It is written through atomics and `stp`, or, for
// words no vCPU can reach yet, under the write lock.
unsafe impl Send for CodeCache {}
unsafe impl Sync for CodeCache {}

impl CodeCache {
    /// A cache of `capacity` words at `words`, which the guest sees at `base`,
    /// and its lookup table at `table`.
    ///
    /// # Safety
    /// Both are mapped, writable and not used by anything else in the host for
    /// as long as the cache lives, and `table` is aligned to its slots.
    pub(super) unsafe fn new(
        words: *mut u32,
        base: u64,
        capacity: usize,
        table: *mut [u64; 2],
    ) -> Self {
        let cache = Self {
            state: RwLock::new(State {
                map: CodeMap::new(capacity),
                log: VecDeque::new(),
                retired_at: 0,
                cleared: false,
            }),
            words,
            base,
            capacity,
            table,
            generation: AtomicU64::new(0),
            changes: AtomicU64::new(0),
            retired: AtomicU64::new(0),
            holds: std::array::from_fn(|_| AtomicU64::new(NOWHERE)),
            pages: (0..1_usize << (FILTER_BITS - 6))
                .map(|_| AtomicU64::new(0))
                .collect(),
        };
        cache.empty_table();
        cache
    }

    fn read(&self) -> RwLockReadGuard<'_, State> {
        read_unpoisoned(&self.state)
    }

    fn write(&self) -> RwLockWriteGuard<'_, State> {
        write_unpoisoned(&self.state)
    }

    pub(super) fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    /// What [`Self::place`] wants to know: read before the guest's bytes are.
    pub(super) fn changes(&self) -> u64 {
        self.changes.load(Ordering::SeqCst)
    }

    /// The guest-side address of word `at`.
    pub(super) fn address(&self, at: usize) -> u64 {
        self.base + at as u64 * 4
    }

    /// The word at guest-side address `pc`, if it is in the cache.
    pub(super) fn word_at(&self, pc: u64) -> Option<usize> {
        let at = usize::try_from(pc.checked_sub(self.base)? / 4).ok()?;
        (at < self.capacity).then_some(at)
    }

    /// The address of the translation of `guest`, if there is one.
    ///
    /// The table answers without the lock. A slot goes before the generation of
    /// its drop comes, so a vCPU that enters at the answer, holding itself to a
    /// generation it read earlier, either runs a current unit or is stopped.
    pub(super) fn find(&self, guest: u64) -> Option<u64> {
        let slot = table_slot(guest);
        let [tag, host] = self.slot(slot);
        if tag == guest && tag != EMPTY {
            return Some(host);
        }
        let state = self.read();
        let host = self.address(state.map.word_of(guest)?);
        // Under the lock, so that no drop of the address comes in between.
        fence(Ordering::Release);
        self.set_slot(slot, guest, host);
        Some(host)
    }

    /// Whether an address is translated, for a caller that asks about one
    /// neighbour after the other. The answer may be out of date.
    pub(super) fn probe(&self) -> impl Fn(u64) -> bool + '_ {
        let last = Cell::new((u64::MAX, 0));
        move |ip| {
            let (chunk, at) = (ip / BYTES as u64, ip % BYTES as u64);
            if last.get().0 != chunk {
                last.set((chunk, self.read().map.neighbours(ip)));
            }
            (last.get().1 >> at) & 1 == 1
        }
    }

    /// Put `unit`, translated from bytes read after [`Self::changes`] was
    /// `since`, into the cache, and answer with the address of `guest`.
    pub(super) fn place(&self, guest: u64, unit: &Arc<Template>, since: u64) -> Place {
        let mut guard = self.write();
        let state = &mut *guard;
        if state.changed_since(since, unit.span()) {
            return Place::Stale;
        }
        // Another vCPU was faster.
        if let Some(word) = state.map.word_of(guest) {
            return Place::At(self.address(word));
        }
        let code = unit.code();
        while !state.map.fits(code.len()) {
            if state.map.is_retired() {
                return Place::Retired(state.retired_at);
            }
            let Some(taken) = state.map.make_room(code.len()) else {
                return Place::TooLarge;
            };
            self.write_all(&taken.writes);
            match &taken.addresses {
                Some(addresses) => self.empty_slots(addresses),
                None => self.empty_table(),
            }
            if state.map.is_retired() {
                state.cleared = false;
                self.retire(state);
            }
        }
        let at = state.map.cursor();
        debug_assert!(at.is_multiple_of(2), "the pool is aligned to the unit");
        // The words first: a branch into them is what makes them reachable.
        self.store_code(at, code);
        let writes = state.map.insert(at, unit);
        for write in &writes {
            self.store_words(write.at, &write.words);
        }
        let host = state.map.word_of(guest).map(|word| self.address(word));
        // Or the first indirect branch to it comes back only to have its slot
        // filled. Another address keeps a slot it has: that one was looked up.
        let slot = table_slot(guest);
        if let Some(host) = host
            && self.slot(slot)[0] == EMPTY
        {
            // As in `find`.
            fence(Ordering::Release);
            self.set_slot(slot, guest, host);
        }
        drop(guard);
        // Not under the lock, where every other vCPU that looks for a unit would
        // wait for it. One that comes here first finds free words, which send it
        // back, or a stub that was not patched yet, which still works.
        self.flush(at, code.len());
        for write in &writes {
            self.flush(write.at, write.words.len());
        }
        host.map_or(Place::Stale, Place::At)
    }

    /// Every vCPU has left the words retired at `generation`: clear them and
    /// retire them once more, or hand them out if that is done.
    pub(super) fn reuse(&self, generation: u64) {
        let mut state = self.write();
        let state = &mut *state;
        if state.retired_at != generation || !state.map.is_retired() {
            return;
        }
        if state.cleared {
            state.map.reuse();
            return;
        }
        for words in state.map.retired_words() {
            assert!(words.end <= self.capacity, "outside the code cache");
            // SAFETY: in range, and no vCPU stands in them.
            unsafe {
                self.words.add(words.start).write_bytes(0, words.len());
            }
            self.flush(words.start, words.len());
        }
        state.cleared = true;
        self.retire(state);
    }

    /// Take away every translation of a byte of `[start, end)`, whose bytes may
    /// have changed. The generation of that, if there was one: the caller has to
    /// see to it that no vCPU runs on below it.
    pub(super) fn drop_range(&self, start: u64, end: u64) -> Option<u64> {
        if start >= end {
            return None;
        }
        let mut state = self.write();
        let state = &mut *state;
        let units = state.map.units();
        // Without a trampoline for one of the callers, everything goes.
        let everything = (start, end) == (0, u64::MAX);
        let mut retired = false;
        let gone = match (!everything).then(|| state.map.drop_range(start, end)) {
            Some(Some((addresses, writes))) => {
                self.write_all(&writes);
                self.empty_slots(&addresses);
                state.map.units() != units
            }
            _ => {
                state.map.retire_all();
                self.empty_table();
                state.cleared = false;
                self.retire(state);
                retired = true;
                true
            }
        };
        let change = self.changes.load(Ordering::Relaxed) + 1;
        if state.log.len() == LOG {
            state.log.pop_front();
        }
        state.log.push_back((change, start, end));
        self.changes.store(change, Ordering::SeqCst);
        if gone && !retired {
            let _before = self.generation.fetch_add(1, Ordering::SeqCst);
        }
        gone.then(|| self.generation())
    }

    /// The words at the cursor are retired at a new generation.
    fn retire(&self, state: &mut State) {
        state.retired_at = self.generation.load(Ordering::Relaxed) + 1;
        self.retired.store(state.retired_at, Ordering::SeqCst);
        self.generation.store(state.retired_at, Ordering::SeqCst);
    }

    /// The vCPU in `slot` is about to enter guest code at an address it got
    /// when it had seen `generation`, and has no older one.
    pub(super) fn hold(&self, slot: u32, generation: u64) {
        if let Some(hold) = self.holds.get(slot as usize) {
            hold.store(generation, Ordering::SeqCst);
        }
    }

    /// The vCPU in `slot` has no address in the cache any more.
    pub(super) fn release(&self, slot: u32) {
        self.hold(slot, NOWHERE);
    }

    /// Whether the vCPU in `slot` may stand in words retired at `generation`.
    pub(super) fn is_held(&self, slot: usize, generation: u64) -> bool {
        self.holds
            .get(slot)
            .is_some_and(|hold| hold.load(Ordering::SeqCst) < generation)
    }

    /// Whether the vCPU in `slot` may stand in words the cache wants back.
    pub(super) fn is_wanted(&self, slot: u32) -> bool {
        self.is_held(slot as usize, self.retired.load(Ordering::SeqCst))
    }

    /// Say that the page `page` is about to be read for a translation.
    pub(super) fn mark_page(&self, page: u64) {
        if let Some((word, bit)) = self.page_bit(page)
            && word.load(Ordering::Relaxed) & bit == 0
        {
            word.fetch_or(bit, Ordering::Relaxed);
        }
        // With the one in `may_hold`: the translator reads the new bytes, or
        // the writer sees the bit.
        fence(Ordering::SeqCst);
    }

    /// Whether a translation may have been made of `[start, start + len)`, for
    /// a writer that has already written there.
    pub(super) fn may_hold(&self, start: u64, len: u64) -> bool {
        fence(Ordering::SeqCst);
        let last = start.saturating_add(len.saturating_sub(1)) / PAGE_SIZE;
        let pages = start / PAGE_SIZE..=last;
        len != 0
            && pages.into_iter().any(|page| {
                self.page_bit(page * PAGE_SIZE)
                    .is_some_and(|(word, bit)| word.load(Ordering::Relaxed) & bit != 0)
            })
    }

    fn page_bit(&self, page: u64) -> Option<(&AtomicU64, u64)> {
        let hash = (page / PAGE_SIZE).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - FILTER_BITS);
        Some((self.pages.get((hash / 64) as usize)?, 1 << (hash % 64)))
    }

    /// The word in memory at the guest-side address `pc`.
    pub(super) fn word(&self, pc: u64) -> Option<u32> {
        let at = self.word_at(pc)?;
        // SAFETY: in range, and aligned as `new` was promised.
        Some(unsafe { AtomicU32::from_ptr(self.words.add(at)) }.load(Ordering::Acquire))
    }

    /// The guest instruction whose translation holds the host address `pc`.
    pub(super) fn origin(&self, pc: u64) -> Option<u64> {
        let word = self.word_at(pc)?;
        self.read().map.origin(word)
    }

    /// The guest instruction whose translation starts at the host address `pc`.
    pub(super) fn instruction_start(&self, pc: u64) -> Option<u64> {
        let word = self.word_at(pc)?;
        self.read().map.instruction_start(word)
    }

    /// Guest instructions in the unit entered at `guest`.
    pub(super) fn instructions_at(&self, guest: u64) -> Option<usize> {
        self.read().map.instructions_at(guest)
    }

    /// Bytes of the cache the host has memory behind, and bytes of its maps.
    pub(super) fn footprint(&self) -> (usize, usize) {
        let state = self.read();
        (state.map.touched() * 4, state.map.footprint())
    }

    /// Have every core look again at the word at the guest-side address `pc`.
    pub(super) fn refetch(&self, pc: u64) {
        if let Some(at) = self.word_at(pc) {
            self.flush(at, 1);
        }
    }

    fn write_all(&self, writes: &[Write]) {
        for write in writes {
            self.store_words(write.at, &write.words);
            self.flush(write.at, write.words.len());
        }
    }

    /// Write `code` to the free words from `at` on, for [`Self::flush`] to make
    /// fetchable. Under the write lock.
    fn store_code(&self, at: usize, code: &[[u8; 4]]) {
        assert!(at + code.len() <= self.capacity, "outside the code cache");
        // SAFETY: in range. The bytes are the words as this CPU has them in
        // memory.
        unsafe {
            let to = self.words.add(at).cast();
            std::ptr::copy_nonoverlapping(code.as_ptr(), to, code.len());
        }
    }

    /// Write `words` from word `at` on, for [`Self::flush`] to make fetchable.
    /// Under the write lock. One word may be one a vCPU is running; more are out
    /// of its reach.
    fn store_words(&self, at: usize, words: &[u32]) {
        assert!(at + words.len() <= self.capacity, "outside the code cache");
        // SAFETY: in range, and aligned as `new` was promised. A single word is
        // replaced in one access, so a vCPU fetches the old or the new one.
        unsafe {
            let to = self.words.add(at);
            match words {
                [word] => AtomicU32::from_ptr(to).store(*word, Ordering::Release),
                _ => std::ptr::copy_nonoverlapping(words.as_ptr(), to, words.len()),
            }
        }
    }

    fn flush(&self, at: usize, len: usize) {
        assert!(at + len <= self.capacity, "outside the code cache");
        // SAFETY: in range.
        unsafe { super::hv::flush_code(self.words.add(at).cast(), len * 4) };
    }

    /// Slot `at` of the lookup table: guest address, host address.
    fn slot(&self, at: u64) -> [u64; 2] {
        assert!(at < 1 << TABLE_BITS);
        let (tag, host);
        // SAFETY: in range and aligned to 16 bytes. Every Apple CPU has LSE2,
        // which makes this one access, like the guest's own `ldp`.
        unsafe {
            asm!("ldp {tag}, {host}, [{at}]", at = in(reg) self.table.add(at as usize),
                 tag = out(reg) tag, host = out(reg) host,
                 options(nostack, preserves_flags, readonly));
        }
        [tag, host]
    }

    fn set_slot(&self, at: u64, guest: u64, host: u64) {
        assert!(at < 1 << TABLE_BITS);
        // SAFETY: as in `slot`.
        unsafe {
            asm!("stp {guest}, {host}, [{at}]", at = in(reg) self.table.add(at as usize),
                 guest = in(reg) guest, host = in(reg) host,
                 options(nostack, preserves_flags));
        }
    }

    fn empty_slots(&self, addresses: &[u64]) {
        for &ip in addresses {
            self.set_slot(table_slot(ip), EMPTY, 0);
        }
    }

    fn empty_table(&self) {
        for at in 0..1 << TABLE_BITS {
            self.set_slot(at, EMPTY, 0);
        }
    }

    /// Go on with a small part of the cache: segments of so many words.
    #[cfg(test)]
    pub(super) fn shrink(&self, segment_words: usize, segments: usize) {
        self.write().map = CodeMap::with_parts(segment_words, segments, 256);
    }

    #[cfg(test)]
    pub(super) fn is_translated(&self, guest: u64) -> bool {
        self.read().map.word_of(guest).is_some()
    }
}

impl State {
    /// Whether a byte of `[span.0, span.1)` may have changed after change
    /// `since`.
    fn changed_since(&self, since: u64, span: (u64, u64)) -> bool {
        let Some(&(oldest, ..)) = self.log.front() else {
            return false;
        };
        oldest > since + 1
            || self
                .log
                .iter()
                .rev()
                .take_while(|&&(change, ..)| change > since)
                .any(|&(_, first, end)| first < span.1 && span.0 < end)
    }
}
