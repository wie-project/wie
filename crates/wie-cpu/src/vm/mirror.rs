//! Stage 1, derived from [`GuestMemory`].
//!
//! The VM's guest pages do not live in the VM: they are the mmap arenas
//! [`GuestMemory`] already owns, and the only thing the VM needs is a stage-1
//! page table that points at them. That keeps one memory authority — regions,
//! page rights, `VirtualAlloc`/`Protect`/`Free`/`Query` and the mapping
//! generation are all `GuestMemory`'s — so the iced interpreter can run on the
//! same bytes the translated code does. Without that, an unsupported
//! instruction has no way to execute.
//!
//! # Pages are mapped when the guest touches them
//!
//! A committed page gets no descriptor until translated code faults on it:
//! [`Mirror::fault_in`] maps the pages around the fault and the access runs
//! again. Mapping at commit time instead cost the whole of a small guest's
//! start-up — the guest heap alone commits 1 GiB, 262 144 descriptors, most of
//! it never touched. So a change to guest memory only has to
//! [`Mirror::refresh`] what is already mapped.
//!
//! Host memory gets guest-physical addresses in [`ATTACH_WINDOW`] pieces of its
//! arena, one `hv_vm_map` per piece. A page `GuestMemory` does not map is left
//! unmapped, so a guest access to it faults and becomes an
//! `InvalidMemoryAccess`.
//!
//! # A page holding translated code is read-only in stage 1
//!
//! Translated code is keyed by guest address, so a store to a page that has a
//! translation makes that translation stale — and x86-64 has no icache hazard,
//! so a guest that patches its own code (`VirtualProtect` to a writable
//! protection, write, protect back) is *correct* in not calling
//! `FlushInstructionCache`, and a JIT that writes into a page it is still
//! executing from never calls it at all. `GuestMemory`'s write bit alone
//! therefore answers the wrong question: nothing tells the engine its
//! translations went stale.
//!
//! So [`Mirror::code_pages`] makes stage 1 answer it instead. A page the engine
//! has translated is mapped read-only whatever its protection, and the store
//! that would have patched it faults; [`Mirror::fault_in`] hands the write
//! back and tells the engine which page changed, so it can drop exactly that
//! page's translations ([`Fault::CodeWritten`]).

use std::collections::{BTreeMap, BTreeSet};

use smallvec::SmallVec;

use super::hv::Vm;
use crate::mem::{GuestMemory, PagesApart};

const PAGE: u64 = 0x1000;
/// How much one fault maps, aligned: a sequential walk over fresh memory then
/// exits once per 256 KiB, not once per page.
const FAULT_AROUND: u64 = 64 * PAGE;
/// How much of an arena one `hv_vm_map` covers. Whole windows never overlap, and
/// a large reservation does not spend the physical window all at once.
const ATTACH_WINDOW: usize = 16 << 20;
/// The granule `hv_vm_map` works in; see [`Vm::attach_host`].
const IPA_GRANULE: u64 = super::hv::IPA_GRANULE;

/// One mapped guest page as stage 1 holds it.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Entry {
    /// Guest-physical address of the page.
    pa: u64,
    /// `AP[2]`: writable from the guest, or read-only.
    read_only: bool,
}

/// What stage 1 made of a data abort — which is everything it knows about one:
/// whether the guest may make the access, and whether the page it names holds
/// translated code.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Fault {
    /// The guest may not make this access: it is the guest's fault to take.
    Refused,
    /// Stage 1 allows it now. Run the instruction again where it is.
    Retry,
    /// Self-modifying code. `page` held translated code and the guest does own
    /// the store, so it is writable in stage 1 again — but the translations of
    /// `page` are stale, and the engine drops them (and tells its peers).
    ///
    /// The store itself has not retired, so the engine must *execute* it
    /// against the new bytes rather than resume at the fault: a resumed unit
    /// still holds the direct branches it compiled, into the very translations
    /// the store just invalidated.
    CodeWritten(u64),
}

/// A piece of an arena that has been given guest-physical addresses.
struct Attached {
    /// A guest address inside the arena, to ask whether it still exists.
    va: u64,
    /// [`crate::mem`]'s serial of the arena: its host address is no identity,
    /// because the next `mmap` after a release can return it again, and a hit
    /// on the address alone hands the guest the dead arena's pages.
    arena: u64,
    host: usize,
    ipa: u64,
    len: u64,
}

#[derive(Default)]
pub struct Mirror {
    /// Attached arena windows by `(host start, arena serial)`. Keyed, not
    /// scanned: a guest-sized process attaches dozens of windows and every
    /// faulted-in page asks which one holds it. The windows of one arena never
    /// overlap (they are 16 MiB chunks of it), so the nearest key at or below a
    /// host address is the only candidate.
    ///
    /// The serial is part of the key because two arenas can start at the same
    /// host address: two views of one section map the *same* pages, and each
    /// needs its own window (one `hv_vm_map` of those bytes per view) so a
    /// released view detaches only its own.
    attached: BTreeMap<(usize, u64), Attached>,
    /// The same windows grouped by the arena they came from, so
    /// [`Self::detach_dead`] asks `GuestMemory` about one window per arena
    /// instead of one per window — and visits only the arenas that are gone.
    /// A 1 GiB arena is 64 windows, and a sync happens on every protect.
    by_arena: BTreeMap<u64, SmallVec<[usize; 4]>>,
    /// [`GuestMemory::arenas_removed`] when [`Self::detach_dead`] last looked.
    removed: u64,
    /// `(ipa, len)` given back by dead arenas, so a guest that allocates and
    /// releases in a loop does not use the physical window up.
    free: Vec<(u64, u64)>,
    /// Mapped pages only, ordered so a sync can find the ones in its range
    /// that stopped being committed.
    pages: BTreeMap<u64, Entry>,
    /// Page-aligned guest addresses whose bytes have been translated, forced
    /// read-only in stage 1 by [`Mirror::apply`].
    ///
    /// A page enters on translation ([`Mirror::mark_code`]) and leaves on the
    /// self-modifying store that faults on it ([`Mirror::fault_in`]) — so the
    /// write cost is one fault per page per patch, not one per store. It is
    /// *not* cleared when translations are dropped: an eviction or a capacity
    /// recycle knows nothing about the pages a peer still holds, and the entry
    /// costs only the next store's fault, which takes it out anyway.
    code_pages: BTreeSet<u64>,
    /// Pages just taken out of `code_pages` whose drop is not published yet
    /// ([`Self::drop_published`]).
    leaving: Vec<u64>,
}

impl Mirror {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Pages currently mapped, for diagnostics.
    #[must_use]
    pub fn mapped_pages(&self) -> usize {
        self.pages.len()
    }

    /// `(ipa, len)` of every arena window this mirror attached, so a session
    /// that is tearing down can unmap them and hand their guest-physical
    /// addresses back ([`super::hv::VmShared`]'s `Drop`). A window's bytes stay
    /// `GuestMemory`'s; only the address goes away.
    pub(crate) fn attached_runs(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        self.attached.values().map(|run| (run.ipa, run.len))
    }

    /// `(ipa, len)` of the windows of dead arenas this mirror already unmapped
    /// and keeps for reuse ([`Self::attach`]). They are unmapped, not free: a
    /// session that tears down hands the addresses back with these too, or every
    /// arena a guest released would leak out of the process's window.
    pub(crate) fn released_runs(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        self.free.iter().copied()
    }

    /// Map every committed page of `[va, va + len)` and unmap the rest.
    ///
    /// # Errors
    /// A host range could not be given guest-physical addresses, or the VM's
    /// physical window is full.
    pub fn map(&mut self, vm: &mut Vm, mem: &GuestMemory, va: u64, len: u64) -> Result<(), String> {
        let (first, end) = pages_of(va, len);
        // Only committed pages are walked: a reservation costs nothing here.
        let wanted: Vec<u64> = mem
            .committed_ranges(first, end)
            .into_iter()
            .flat_map(|(from, to)| (from..to).step_by(PAGE as usize))
            .collect();
        // `wanted` is in address order.
        let gone: Vec<u64> = self
            .mapped_in(first, end)
            .filter(|at| wanted.binary_search(at).is_err())
            .collect();
        let mut pages = gone;
        pages.extend(wanted);
        self.apply(vm, mem, pages)?;
        self.detach_dead(vm, mem)
    }

    /// Bring the pages of `[va, va + len)` that are already mapped in line with
    /// `mem`, after a protect, a decommit or a release.
    ///
    /// # Errors
    /// As [`Self::map`].
    pub fn refresh(
        &mut self,
        vm: &mut Vm,
        mem: &GuestMemory,
        va: u64,
        len: u64,
    ) -> Result<(), String> {
        let (first, end) = pages_of(va, len);
        let mapped: Vec<u64> = self.mapped_in(first, end).collect();
        self.apply(vm, mem, mapped)?;
        self.detach_dead(vm, mem)
    }

    /// Register every page of `[va, va + len)` as holding translated code, and
    /// take their write permission away in stage 1 if they still have it.
    ///
    /// Called once per translated unit, so the common case is that every page
    /// is already registered and nothing is written and no TLB is flushed —
    /// which is what makes this affordable on a path that runs at every
    /// translation.
    ///
    /// Returns whether a mapped page lost its write permission: only this
    /// vCPU's TLB has been flushed then, and a peer running guest code may
    /// still store through its own cached writable entry
    /// ([`Vm::shoot_down_peers`]).
    ///
    /// # Errors
    /// Flushing the TLB of a page whose write permission was just removed.
    pub fn mark_code(&mut self, vm: &mut Vm, va: u64, len: u64) -> Result<bool, String> {
        let (first, end) = pages_of(va, len);
        let mut changed = false;
        for at in (first..end).step_by(PAGE as usize) {
            self.code_pages.insert(at);
            // Unmapped pages are the common case for code: nothing maps
            // `GuestMemory` until the guest touches it. `apply` takes the flag
            // from `code_pages` when the page does get mapped, so leaving it
            // alone here is not a hole.
            if let Some(entry) = self.pages.get_mut(&at)
                && !entry.read_only
            {
                entry.read_only = true;
                vm.set_page_pa(at, Some(entry.pa), true);
                changed = true;
            }
        }
        if changed {
            vm.invalidate_stage1()?;
        }
        Ok(changed)
    }

    /// Whether a vCPU may have a translation of a page of `[va, va + len)` that
    /// no published drop names. Pages stay registered when their translations
    /// are dropped, so `true` may be out of date and `false` never is.
    #[must_use]
    pub fn holds_code(&self, va: u64, len: u64) -> bool {
        let (first, end) = pages_of(va, len);
        first < end
            && (self.code_pages.range(first..end).next().is_some()
                || self.leaving.iter().any(|at| (first..end).contains(at)))
    }

    /// The drop of a page [`Self::fault_in`] or [`Self::reclaim_code`] took the
    /// mark from is published. Until then a peer still holds its translations,
    /// though the mark is gone.
    pub fn drop_published(&mut self, page: u64) {
        if let Some(at) = self.leaving.iter().position(|&left| left == page) {
            self.leaving.swap_remove(at);
        }
    }

    /// Undo a [`Self::mark_code`] a peer made of `page` while this vCPU was
    /// storing to it from the host, outside stage 1.
    ///
    /// A store that faulted with [`Fault::CodeWritten`] and is then run by the
    /// interpreter writes the page directly, so it never meets a protection
    /// the page regained between the fault and the write — and a peer that
    /// re-marked the page in that window has translated the bytes from before
    /// the store. Returns whether that happened, in which case the page is
    /// writable again and the caller drops its translations a second time.
    ///
    /// # Errors
    /// Flushing the TLB of the page whose write permission came back.
    pub fn reclaim_code(&mut self, vm: &mut Vm, page: u64) -> Result<bool, String> {
        if !self.code_pages.remove(&page) {
            return Ok(false);
        }
        self.leaving.push(page);
        if let Some(entry) = self.pages.get_mut(&page) {
            entry.read_only = false;
            vm.set_page_pa(page, Some(entry.pa), false);
        }
        vm.invalidate_stage1()?;
        Ok(true)
    }

    /// Handle a data abort at `va`. What stage 1 makes of it, which is
    /// everything the fault needs: whether the guest may make the access, and
    /// whether the page is one whose translations are now stale.
    ///
    /// The decision is made from `mem`, not from what is mapped here: a peer
    /// vCPU may have mapped the page between this one's fault and now.
    ///
    /// # Errors
    /// As [`Self::map`].
    pub fn fault_in(
        &mut self,
        vm: &mut Vm,
        mem: &GuestMemory,
        va: u64,
        write: bool,
    ) -> Result<Fault, String> {
        let page = va & !(PAGE - 1);
        match mem.page_host(page) {
            Some((_, writable)) if writable || !write => {}
            _ => return Ok(Fault::Refused),
        }
        // Self-modifying code. The page is read-only in stage 1 only because it
        // holds translated code (a protection that denied the store was refused
        // above), so the guest does own this write: hand it back and name the
        // page, and the caller drops what the store invalidates. One fault per
        // patch, and no page left writable for a peer to stumble through.
        if write && self.code_pages.remove(&page) {
            self.leaving.push(page);
            if let Some(entry) = self.pages.get_mut(&page) {
                entry.read_only = false;
                vm.set_page_pa(page, Some(entry.pa), false);
            }
            vm.invalidate_stage1()?;
            return Ok(Fault::CodeWritten(page));
        }
        let from = va & !(FAULT_AROUND - 1);
        let around: Vec<u64> = (from..from.saturating_add(FAULT_AROUND))
            .step_by(PAGE as usize)
            .filter(|&at| at == page || !self.pages.contains_key(&at))
            .collect();
        self.apply(vm, mem, around)?;
        Ok(Fault::Retry)
    }

    /// Unmap what belongs to arenas that no longer exist, which also lets the
    /// host have their memory back.
    ///
    /// `mem` names the arenas released last. When more went than it remembers,
    /// liveness is decided once per arena, from one of its windows: the windows
    /// of one arena share its serial, so one `host_extent` answers for all of
    /// them. Only the windows of an arena that is gone are visited. Nothing was
    /// released since the last look is the common case, and costs one comparison.
    fn detach_dead(&mut self, vm: &mut Vm, mem: &GuestMemory) -> Result<(), String> {
        let removed = mem.arenas_removed();
        if removed == self.removed {
            return Ok(());
        }
        let dead = match mem.arenas_removed_since(self.removed) {
            Some(gone) => gone.collect(),
            None => dead_arenas(&self.by_arena, |arena, host| {
                // An arena's serial is never reused (see `Attached::arena`), so
                // the first window still naming it answers for all of them.
                self.attached
                    .get(&(host, arena))
                    .is_some_and(|run| mem.host_extent(run.va).is_some_and(|e| e.serial == arena))
            }),
        };
        for arena in dead {
            for host in self.by_arena.remove(&arena).unwrap_or_default() {
                if let Some(run) = self.attached.remove(&(host, arena)) {
                    vm.detach_host(run.ipa, run.len)?;
                    self.free.push((run.ipa, run.len));
                }
            }
        }
        self.removed = removed;
        Ok(())
    }

    /// Run `replace`, which puts other host pages in the place of `pages`, while
    /// the VM does not map them, and give it the new ones at the same addresses.
    /// The guest faults its own way back to them.
    ///
    /// # Errors
    /// The hypervisor refused, or the TLB could not be flushed.
    pub(crate) fn replace(
        &mut self,
        vm: &mut Vm,
        pages: &PagesApart,
        replace: &mut dyn FnMut(),
    ) -> Result<(), String> {
        if self.demap(vm, pages.guest.start, pages.guest.end) {
            vm.invalidate_stage1()?;
        }
        let end = pages.host + (pages.guest.end - pages.guest.start) as usize;
        let first = pages.host.saturating_sub(ATTACH_WINDOW - 1);
        let parts: SmallVec<[(usize, u64, u64); 2]> = self
            .attached
            .range((first, 0)..(end, 0))
            .filter(|(_, run)| run.arena == pages.arena)
            .filter_map(|(_, run)| {
                let from = run.host.max(pages.host);
                let to = end.min(run.host + run.len as usize);
                let ipa = run.ipa + (from - run.host) as u64;
                (from < to).then(|| (from, ipa, (to - from) as u64))
            })
            .collect();
        for &(_, ipa, len) in &parts {
            vm.detach_host(ipa, len)?;
        }
        replace();
        for &(host, ipa, len) in &parts {
            vm.attach_host_at(host as *mut u8, ipa, len)?;
        }
        Ok(())
    }

    fn mapped_in(&self, first: u64, end: u64) -> impl Iterator<Item = u64> + '_ {
        self.pages.range(first..end.max(first)).map(|(&at, _)| at)
    }

    /// Write the descriptor of each page of `pages` as `mem` has it now, and
    /// flush the TLB if a descriptor that was already valid changed. A fresh one
    /// needs no flush: the TLB does not hold invalid entries.
    ///
    /// The pages `PageMap` has no storage for are taken out in runs. Asking
    /// [`GuestMemory::page_host`] about one costs a search of the page map and
    /// another of the arena set, and for a page that is `Free` or `Reserved` the
    /// only answer it has is that there is nothing there — which one walk of the
    /// page map for the whole span says first, for every page of a freed heap.
    fn apply(&mut self, vm: &mut Vm, mem: &GuestMemory, pages: Vec<u64>) -> Result<(), String> {
        let pages = ordered(pages);
        let mut span: Option<(u64, u64)> = None;
        for &at in &pages {
            span = Some(match span {
                Some((first, last)) => (first.min(at), last.max(at)),
                None => (at, at),
            });
        }
        let Some((first, last)) = span else {
            return Ok(());
        };
        let live = mem.committed_ranges(first, last + PAGE);
        let (mapped, dead) = partition(&pages, &live);
        let mut stale = false;
        for at in mapped {
            stale |= self.apply_page(vm, mem, at)?;
        }
        for (from, end) in dead {
            stale |= self.demap(vm, from, end);
        }
        if stale {
            vm.invalidate_stage1()?;
        }
        Ok(())
    }

    /// One page `PageMap` does map: its descriptor, and whether the old one was
    /// valid.
    fn apply_page(&mut self, vm: &mut Vm, mem: &GuestMemory, at: u64) -> Result<bool, String> {
        let entry = match mem.page_host(at) {
            Some((host, writable)) => Some(Entry {
                pa: match self.ipa_of(mem, at, host) {
                    Some(ipa) => ipa,
                    None => self.attach(vm, mem, at, host)?,
                },
                read_only: !writable || self.code_pages.contains(&at),
            }),
            None => None,
        };
        let old = match entry {
            Some(entry) => self.pages.insert(at, entry),
            None => self.pages.remove(&at),
        };
        if old == entry {
            return Ok(false);
        }
        vm.set_page_pa(at, entry.map(|e| e.pa), entry.is_some_and(|e| e.read_only));
        Ok(old.is_some())
    }

    /// Take the mapped pages of `[first, end)` out of `self.pages` and out of
    /// stage 1, one pass over the map and one descriptor table walk per 2 MiB
    /// block. Returns whether any of them had a descriptor.
    fn demap(&mut self, vm: &mut Vm, first: u64, end: u64) -> bool {
        let gone = self.forget(first, end);
        if gone {
            vm.clear_pages(first, end);
        }
        gone
    }

    /// [`Self::demap`] without the descriptor writes: the pages are dropped from
    /// `self.pages` and the caller clears stage 1.
    fn forget(&mut self, first: u64, end: u64) -> bool {
        let gone: Vec<u64> = self.pages.range(first..end).map(|(&at, _)| at).collect();
        for at in &gone {
            self.pages.remove(at);
        }
        !gone.is_empty()
    }

    /// Give the arena window holding `host` (the page of guest `va`)
    /// guest-physical addresses, and return the page's.
    ///
    /// `hv_vm_map` works in intermediate-physical granules; an arena starts on
    /// one, and [`Vm::attach_host`] rounds the length up.
    fn attach(
        &mut self,
        vm: &mut Vm,
        mem: &GuestMemory,
        va: u64,
        host: usize,
    ) -> Result<u64, String> {
        let arena = mem
            .host_extent(va)
            .ok_or_else(|| format!("mirror: {va:#x} has no arena"))?;
        let from = (host - arena.base) / ATTACH_WINDOW * ATTACH_WINDOW;
        let len = ATTACH_WINDOW.min(arena.size - from) as u64;
        let len = (len + IPA_GRANULE - 1) & !(IPA_GRANULE - 1);
        let start = arena.base + from;
        let ipa = match self.free.iter().position(|&(_, free)| free == len) {
            Some(at) => {
                let (ipa, _) = self.free.swap_remove(at);
                vm.attach_host_at(start as *mut u8, ipa, len)?;
                ipa
            }
            None => vm.attach_host(start as *mut u8, len)?,
        };
        self.attached.insert(
            (start, arena.serial),
            Attached {
                va,
                arena: arena.serial,
                host: start,
                ipa,
                len,
            },
        );
        self.by_arena.entry(arena.serial).or_default().push(start);
        Ok(ipa + (host - start) as u64)
    }

    /// Guest-physical address of the host page behind `va`, if its arena has
    /// been [`Self::attach`]ed there.
    fn ipa_of(&self, mem: &GuestMemory, va: u64, host: usize) -> Option<u64> {
        let arena = mem.host_extent(va)?.serial;
        // `(host, arena)` is the exact key when this arena has a window starting
        // at the page's host address; a window that starts earlier sorts before
        // it and answers for a page inside its own span.
        self.attached
            .range(..=&(host, arena))
            .next_back()
            .filter(|&(_, run)| run.arena == arena && host < run.host + run.len as usize)
            .map(|(_, run)| run.ipa + (host - run.host) as u64)
    }
}

/// The arenas whose windows are no longer theirs, asked about once each.
///
/// `alive` is the question for one window of an arena, and the windows of one
/// arena share their fate: asking per window is what made a sync walk every
/// attached window — 64 of them for a 1 GiB arena — to find none.
fn dead_arenas(
    by_arena: &BTreeMap<u64, SmallVec<[usize; 4]>>,
    mut alive: impl FnMut(u64, usize) -> bool,
) -> Vec<u64> {
    by_arena
        .iter()
        .filter(|&(&arena, hosts)| hosts.first().is_some_and(|&host| !alive(arena, host)))
        .map(|(&arena, _)| arena)
        .collect()
}

/// Whether one of `live`'s committed runs covers page `at`.
fn committed(live: &[(u64, u64)], at: u64) -> bool {
    let pos = live.partition_point(|&(from, _)| from <= at);
    pos > 0 && at < live[pos - 1].1
}

/// `pages` in address order, one entry each.
///
/// [`partition`] coalesces adjacent dead pages into one run, so the order it is
/// handed decides how many runs come out: a span assembled from two ordered
/// pieces — [`Mirror::map`]'s `gone` then its `wanted` — runs backwards at the
/// seam, and every page a run names costs a descriptor-table walk.
fn ordered(mut pages: Vec<u64>) -> Vec<u64> {
    pages.sort_unstable();
    pages.dedup();
    pages
}

/// Split `pages` into the ones a committed run covers and the runs no run
/// covers, half-open. A run is what stage 1 is cleared a block at a time for, so
/// the pages have to reach [`Mirror::demap`] as runs and not one at a time.
///
/// `pages` must be what [`ordered`] returns: the pages of a freed span only
/// arrive adjacent once they are in address order.
fn partition(pages: &[u64], live: &[(u64, u64)]) -> (Vec<u64>, Vec<(u64, u64)>) {
    let mut mapped: Vec<u64> = Vec::with_capacity(pages.len());
    let mut dead: Vec<(u64, u64)> = Vec::new();
    for &at in pages {
        if committed(live, at) {
            mapped.push(at);
            continue;
        }
        match dead.last_mut() {
            Some((_, end)) if *end == at => *end = at + PAGE,
            _ => dead.push((at, at + PAGE)),
        }
    }
    (mapped, dead)
}

/// `[va, va + len)` widened to whole pages.
fn pages_of(va: u64, len: u64) -> (u64, u64) {
    if len == 0 {
        return (va, va);
    }
    let end = va.saturating_add(len).saturating_add(PAGE - 1) & !(PAGE - 1);
    (va & !(PAGE - 1), end)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Committed when it matters: `[0x1000, 0x5000)` and `[0x7000, 0x8000)`,
    /// with `[0x5000, 0x7000)` reserved and `[0x8000, ...)` free — what a guest
    /// heap looks like after its middle was given back.
    fn live() -> Vec<(u64, u64)> {
        vec![(0x1000, 0x5000), (0x7000, 0x8000)]
    }

    fn entry(pa: u64) -> Entry {
        Entry {
            pa,
            read_only: false,
        }
    }

    /// A refresh of a freed span must not ask about one page at a time: the page
    /// map says which pages have storage for the whole span at once, and what is
    /// left of the span is the runs stage 1 is cleared by.
    #[test]
    fn a_freed_span_leaves_as_runs() {
        let (mapped, dead) = partition(&[0x1000, 0x2000, 0x2000 + PAGE], &live());
        assert_eq!(mapped, [0x1000, 0x2000, 0x3000]);
        assert!(dead.is_empty());

        // The reserved and the freed pages of one refresh, in map order: the
        // dead ones are one run, and only the committed page is looked up.
        let (mapped, dead) = partition(&[0x3000, 0x5000, 0x6000, 0x7000, 0x8000], &live());
        assert_eq!(mapped, [0x3000, 0x7000]);
        assert_eq!(dead, [(0x5000, 0x7000), (0x8000, 0x9000)]);

        // Nothing at all is the common case for a protect on a fresh range.
        assert_eq!(partition(&[], &live()), (Vec::new(), Vec::new()));
    }

    /// A span that arrives out of address order — `map` hands over its `gone`
    /// pages and then its `wanted` ones — must still leave the dead pages as
    /// runs: `partition` only coalesces adjacent arrivals, and one run per page
    /// is one `demap` per page, which is the cost a freed heap pays for.
    #[test]
    fn a_span_is_ordered_before_it_is_partitioned() {
        let gone = [0x5000, 0x9000];
        let wanted = [0x3000, 0x6000];
        let mut pages = gone.to_vec();
        pages.extend(wanted);

        let (mapped, dead) = partition(&ordered(pages.clone()), &live());
        assert_eq!(mapped, [0x3000]);
        assert_eq!(dead, [(0x5000, 0x7000), (0x9000, 0xa000)]);

        // In the order they were assembled, the same pages break the run at the
        // seam: `0x6000` is no longer the page after `0x9000`.
        let (_, uncoalesced) = partition(&pages, &live());
        assert_eq!(
            uncoalesced,
            [(0x5000, 0x6000), (0x9000, 0xa000), (0x6000, 0x7000)],
            "three runs where there are two"
        );

        // A page named twice is visited once.
        assert_eq!(ordered(vec![0x2000, 0x1000, 0x2000]), [0x1000, 0x2000]);
    }

    /// The binary search over the committed runs has to be exact at both ends:
    /// the first page of a run is storage, the one past its end is not.
    #[test]
    fn a_committed_run_covers_its_pages_and_no_others() {
        let live = live();
        assert!(committed(&live, 0x1000));
        assert!(committed(&live, 0x4000));
        assert!(!committed(&live, 0x5000));
        assert!(!committed(&live, 0x6000));
        assert!(committed(&live, 0x7000));
        assert!(!committed(&live, 0x8000));
        assert!(!committed(&live, 0x0));
        assert!(!committed(&[], 0x1000));
    }

    /// Clearing the pages of a run takes them out of the map in one pass, and
    /// says whether stage 1 has anything to clear — the flag that decides the
    /// TLB shoot-down.
    #[test]
    fn a_run_of_pages_is_forgotten_in_one_pass() {
        let mut mirror = Mirror::new();
        for at in [0x1000, 0x2000, 0x4000] {
            mirror.pages.insert(at, entry(at));
        }
        assert!(mirror.forget(0x1000, 0x5000), "three descriptors to clear");
        assert_eq!(mirror.mapped_pages(), 0);
        assert!(!mirror.forget(0x1000, 0x5000), "nothing left to clear");
        // A page outside the run is untouched.
        mirror.pages.insert(0x9000, entry(0x9000));
        assert!(!mirror.forget(0x1000, 0x5000));
        assert_eq!(mirror.mapped_pages(), 1);
    }

    /// A released arena is a question about one of its windows, not about all
    /// of them: 64 windows of a 1 GiB arena must not be 64 lookups on a sync
    /// that released nothing.
    #[test]
    fn a_dead_arena_is_asked_about_once() {
        let mut by_arena: BTreeMap<u64, SmallVec<[usize; 4]>> = BTreeMap::new();
        by_arena.insert(7, smallvec::smallvec![0x1000, 0x2000, 0x3000]);
        by_arena.insert(9, smallvec::smallvec![0x4000]);
        let mut asked: Vec<(u64, usize)> = Vec::new();
        let dead = dead_arenas(&by_arena, |arena, host| {
            asked.push((arena, host));
            arena != 9
        });
        // One question per arena, on its first window, and only the arena whose
        // windows are gone comes back.
        assert_eq!(asked, [(7, 0x1000), (9, 0x4000)]);
        assert_eq!(dead, [9]);
        // Nothing attached is nothing to ask.
        assert!(dead_arenas(&BTreeMap::new(), |_, _| false).is_empty());
    }
}
