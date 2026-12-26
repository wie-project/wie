//! Contiguous anonymous `mmap` arenas for guest VA ranges.
//!
//! Soft translation only: host VA is OS-chosen (`mmap` with null hint). Guest VA
//! never equals host VA by design.
//!
//! **Ownership:** each [`MmapArena`] owns its `mmap` / `munmap`. Pointers returned
//! by [`ArenaSet::page_data_ptr`] / [`ArenaSet::host_ptr_for_va`] are non-owning
//! and stay valid only while the arena set (and the covering arena) is alive.
//! the fast TLB and any future radix leaves must not free these pointers.

#![allow(
    unsafe_code // libc mmap/munmap + forming page slices from raw mapping
)]

use std::collections::VecDeque;
use std::ops::Range;
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

use super::backend::{PAGE_SIZE, PAGE_SIZE_USIZE};
use super::shared::SharedPages;
use super::vad::align_down;
use crate::CpuError;
use foldhash::HashMapExt; // foldhash::HashMap::new is not an inherent method on the alias

/// One contiguous mapping covering a guest VA range.
///
/// Usually one anonymous `mmap` this arena owns. A **borrowed** arena is a
/// section view: `host` points into [`SharedPages`] another object owns, so the
/// bytes are the same physical pages every view of that section sees, and
/// `Drop` must not `munmap` them (see [`Self::borrowed`]).
pub(super) struct MmapArena {
    /// Inclusive guest base (page-aligned).
    guest_base: u64,
    /// Byte length (page-aligned, non-zero for live arenas).
    size: usize,
    /// Host mapping base from `mmap` (null after drop).
    host: *mut u8,
    /// Last host `mprotect` applied per host frame (guest frame VA → prot).
    ///
    /// Absent = the `mmap` default (`PROT_READ | PROT_WRITE`), so a freshly
    /// mapped arena needs zero syscalls: `sync_host_protect` recomputes the
    /// same RW for uniform RW pages and we skip the no-op call.
    host_prot: foldhash::HashMap<u64, i32>,
    /// Never reused, unlike `host`: `mmap` hands a released arena's address to
    /// the next one, so whoever remembers an arena has to remember this.
    serial: u64,
    /// Pages this arena borrows instead of owning — `Some` for a section view.
    ///
    /// Keeps them alive for as long as the view is mapped, and marks the arena
    /// as one this address space must not change at the host level: the pages
    /// belong to every other view of the same section, in every other session
    /// (so no `munmap`, `mprotect`, `madvise` or decommit zeroing).
    borrowed: Option<Arc<SharedPages>>,
    /// A private mapping of a file: a page the kernel is told it may drop comes
    /// back with the file's bytes, not with zeros.
    from_file: bool,
}

/// The next [`MmapArena::serial`].
static NEXT_SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

// SAFETY: arenas are only accessed through exclusive/shared borrows on the
// owning backend; not shared across threads.  `host` pointer is immutable
// after construction (never written through mutable references from multiple
// threads); mmap'd memory supports concurrent access.
unsafe impl Send for MmapArena {}
// SAFETY: shared (&) access never mutates the `host` pointer or arena bounds;
// the mmap backing is safe for concurrent reads and non-overlapping writes.
unsafe impl Sync for MmapArena {}

impl Drop for MmapArena {
    fn drop(&mut self) {
        // A borrowed arena's bytes belong to the section (and to its other
        // views): releasing the view only forgets this address space's mapping.
        if self.borrowed.is_some() {
            self.host = std::ptr::null_mut();
            self.size = 0;
            return;
        }
        if !self.host.is_null() && self.size > 0 {
            // SAFETY: `host` came from mmap of exactly `size` bytes.
            unsafe {
                let _ = libc::munmap(self.host.cast(), self.size);
            }
            self.host = std::ptr::null_mut();
            self.size = 0;
        }
    }
}

impl std::fmt::Debug for MmapArena {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MmapArena")
            .field("guest_base", &format_args!("{:#x}", self.guest_base))
            .field("size", &format_args!("{:#x}", self.size))
            .field("host", &self.host)
            .finish()
    }
}

impl MmapArena {
    /// Map a new anonymous private region for `[guest_base, guest_base+size)`.
    ///
    /// `mmap` always requests `PROT_READ | PROT_WRITE`; guest rights are never
    /// expressed here (see [`crate::mem::protect`]).
    pub(super) fn new_mapping(guest_base: u64, size: usize) -> Result<Self, CpuError> {
        if size == 0 {
            return Err(CpuError::Message("mmap arena size 0".into()));
        }
        // SAFETY: anonymous private mapping of `size` is well-defined.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(CpuError::Message(format!(
                "mmap arena failed for guest {guest_base:#x}+{size:#x}"
            )));
        }
        Ok(Self {
            guest_base,
            size,
            host: ptr.cast(),
            host_prot: foldhash::HashMap::new(),
            serial: NEXT_SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            borrowed: None,
            from_file: false,
        })
    }

    /// Map the first `size` bytes of `file` at `guest_base`, privately: pages
    /// are the file's until this address space writes to them.
    pub(super) fn new_from_file(
        guest_base: u64,
        size: usize,
        file: &std::fs::File,
    ) -> Result<Self, CpuError> {
        // SAFETY: a new private mapping; its length and result are checked.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE,
                std::os::fd::AsRawFd::as_raw_fd(file),
                0,
            )
        };
        if size == 0 || ptr == libc::MAP_FAILED {
            return Err(CpuError::Message(format!(
                "mapping a file failed for guest {guest_base:#x}+{size:#x}"
            )));
        }
        Ok(Self {
            guest_base,
            size,
            host: ptr.cast(),
            host_prot: foldhash::HashMap::new(),
            serial: NEXT_SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            borrowed: None,
            from_file: true,
        })
    }

    /// Map `[guest_base, guest_base + size)` of a section onto `pages` at
    /// `offset`: the borrowed form, one of several views of the same bytes.
    ///
    /// `guest_base` and `offset` are host-page aligned by the caller
    /// ([`super::alloc`] checks both), so the guest pages of this arena are host
    /// pages of the allocation and one `hv_vm_map` granule covers them.
    pub(super) fn new_borrowed(
        guest_base: u64,
        size: usize,
        pages: &Arc<SharedPages>,
        offset: usize,
    ) -> Result<Self, CpuError> {
        if size == 0 {
            return Err(CpuError::Message("shared arena size 0".into()));
        }
        let end = offset
            .checked_add(size)
            .ok_or_else(|| CpuError::Message("shared arena span overflow".into()))?;
        if end > pages.len() {
            return Err(CpuError::Message(format!(
                "shared arena {offset:#x}+{size:#x} past the section's {:#x}",
                pages.len()
            )));
        }
        // SAFETY: `[offset, offset + size)` lies inside the live allocation
        // `pages` owns, and the `Arc` clone below keeps it alive for as long as
        // this arena can hand the pointer out.
        let host = unsafe { pages.host().add(offset) };
        Ok(Self {
            guest_base,
            size,
            host,
            host_prot: foldhash::HashMap::new(),
            serial: NEXT_SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            borrowed: Some(Arc::clone(pages)),
            from_file: false,
        })
    }

    /// Whether this arena borrows a section's pages instead of owning an
    /// `mmap` of its own.
    #[inline]
    pub(super) fn is_borrowed(&self) -> bool {
        self.borrowed.is_some()
    }

    #[inline]
    pub(super) fn guest_base(&self) -> u64 {
        self.guest_base
    }

    #[inline]
    pub(super) fn size(&self) -> usize {
        self.size
    }

    #[inline]
    pub(super) fn host(&self) -> *mut u8 {
        self.host
    }

    /// Exclusive end guest VA (`base + size`), saturating.
    #[inline]
    pub(super) fn guest_end(&self) -> u64 {
        let size_u64 = u64::try_from(self.size).unwrap_or(u64::MAX);
        self.guest_base.saturating_add(size_u64)
    }

    #[inline]
    pub(super) fn contains_va(&self, va: u64) -> bool {
        va >= self.guest_base && va < self.guest_end()
    }

    /// Whether this arena is exactly `[address, address+size)`.
    pub(super) fn is_exact_range(&self, address: u64, size: usize) -> bool {
        self.guest_base == address && self.size == size
    }

    /// Mutable slice of the whole arena.
    ///
    /// # Safety
    /// Caller holds an exclusive borrow of the arena for the slice lifetime.
    pub(super) unsafe fn as_slice_mut(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.host, self.size) }
    }
}

/// The host mapping behind a guest address.
#[derive(Debug, Clone, Copy)]
pub(crate) struct HostExtent {
    pub(crate) base: usize,
    pub(crate) size: usize,
    /// Tells this arena from an earlier one at the same `base`.
    pub(crate) serial: u64,
}

/// Host pages about to be replaced: where the guest has them, their first host
/// address, and the [`HostExtent::serial`] of their arena.
pub(crate) struct PagesApart {
    pub(crate) guest: Range<u64>,
    pub(crate) host: usize,
    pub(crate) arena: u64,
}

/// Runs its second argument while nothing but this process maps the pages.
pub(crate) type Apart<'a> = &'a mut dyn FnMut(PagesApart, &mut dyn FnMut());

/// Sorted set of non-overlapping arenas (by guest base).
#[derive(Default)]
pub(super) struct ArenaSet {
    /// Sorted ascending by `guest_base`.
    ///
    /// Behind an [`RwLock`] for the same reason as `PageMap::runs`: the data path
    /// reaches this set through `&self` while VM mutators rebuild it through
    /// `&mut self` on another thread. A plain `Vec` is then read while it is being
    /// reallocated — the reader walks freed memory and reports a page that is
    /// still mapped as `unmapped`, with no generation change to retry on. That is
    /// the measured class in
    /// `mem::tests::a_peer_churn_of_another_region_never_faults_a_stable_access`:
    /// 5 of 20 runs, every one of them `generation unmoved` and none from the
    /// re-resolve bound.
    arenas: RwLock<Vec<MmapArena>>,
    /// How many arenas were dropped so far: whoever keeps something per arena
    /// has nothing to look for while this stands still.
    removed: u64,
    /// The serials of the last [`REMOVED_KEPT`] of them, oldest first.
    lately_removed: VecDeque<u64>,
}

/// Enough for whoever looks after every release, whatever a few peers release
/// at the same time.
const REMOVED_KEPT: usize = 64;

/// What the data path needs from the arena containing a VA, copied out under the
/// read guard so the borrow cannot outlive it.
#[derive(Clone, Copy)]
pub(super) struct ArenaView {
    guest_base: u64,
    size: usize,
    host: *mut u8,
    /// A section view: the pages belong to other views too, so nothing may
    /// touch them at the host level (see [`MmapArena::borrowed`]).
    borrowed: bool,
    /// See [`MmapArena::from_file`].
    from_file: bool,
    /// See [`MmapArena::serial`].
    serial: u64,
}

impl ArenaView {
    #[must_use]
    pub(super) fn guest_base(self) -> u64 {
        self.guest_base
    }

    #[must_use]
    pub(super) fn size(self) -> usize {
        self.size
    }

    #[must_use]
    pub(super) fn host(self) -> *mut u8 {
        self.host
    }

    #[must_use]
    pub(super) fn guest_end(self) -> u64 {
        self.guest_base
            .saturating_add(u64::try_from(self.size).unwrap_or(u64::MAX))
    }

    #[must_use]
    pub(super) fn is_borrowed(self) -> bool {
        self.borrowed
    }
}

impl std::fmt::Debug for ArenaSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArenaSet")
            .field("arenas", &self.read_arenas().len())
            .finish_non_exhaustive()
    }
}

impl ArenaSet {
    #[must_use]
    /// Number of live arenas. Test-only: the production surface asks whether a
    /// VA resolves, never how many mappings back it.
    #[cfg(test)]
    pub(super) fn arena_count(&self) -> usize {
        self.read_arenas().len()
    }

    pub(super) fn new() -> Self {
        Self {
            arenas: RwLock::new(Vec::new()),
            removed: 0,
            lately_removed: VecDeque::new(),
        }
    }

    /// Every arena: guest base, host base, length, and whether it is a view of
    /// pages it does not own.
    pub(super) fn spans(&self) -> Vec<(u64, usize, usize, bool)> {
        let arenas = self.read_arenas();
        let span = |one: &MmapArena| {
            (
                one.guest_base,
                one.host as usize,
                one.size,
                one.is_borrowed(),
            )
        };
        arenas.iter().map(span).collect()
    }

    /// Arenas dropped so far.
    pub(super) fn removed(&self) -> u64 {
        self.removed
    }

    /// The serials of the arenas dropped since [`Self::removed`] was `seen`, or
    /// `None` when they are not all known any more.
    pub(super) fn removed_since(&self, seen: u64) -> Option<impl Iterator<Item = u64> + '_> {
        let new = usize::try_from(self.removed.checked_sub(seen)?).ok()?;
        let known = self.lately_removed.len().checked_sub(new)?;
        Some(self.lately_removed.range(known..).copied())
    }

    /// Read guard, recovering from poison: a panic elsewhere must not turn every
    /// later guest access into a fault (the map is the guest's memory, not the
    /// panicking thread's).
    fn read_arenas(&self) -> RwLockReadGuard<'_, Vec<MmapArena>> {
        self.arenas.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write_arenas(&mut self) -> RwLockWriteGuard<'_, Vec<MmapArena>> {
        self.arenas.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// Binary-search index of the arena that may contain `va` (largest base ≤ va).
    fn candidate_index(arenas: &[MmapArena], va: u64) -> Option<usize> {
        if arenas.is_empty() {
            return None;
        }
        let mut scan_lo = 0_usize;
        let mut scan_hi = arenas.len();
        while scan_lo < scan_hi {
            let scan_mid = scan_lo.saturating_add(scan_hi.saturating_sub(scan_lo) >> 1);
            let Some(a) = arenas.get(scan_mid) else {
                break;
            };
            if a.guest_base() <= va {
                scan_lo = scan_mid.saturating_add(1);
            } else {
                scan_hi = scan_mid;
            }
        }
        scan_lo.checked_sub(1)
    }

    /// Arena containing `va`, copied out under the read guard.
    pub(super) fn find_va(&self, va: u64) -> Option<ArenaView> {
        let arenas = self.read_arenas();
        let arena_index = Self::candidate_index(&arenas, va)?;
        let arena = arenas.get(arena_index)?;
        if !arena.contains_va(va) {
            return None;
        }
        Some(ArenaView {
            guest_base: arena.guest_base(),
            size: arena.size(),
            host: arena.host(),
            borrowed: arena.is_borrowed(),
            from_file: arena.from_file,
            serial: arena.serial,
        })
    }

    /// Whether any arena overlaps `[address, end)`.
    pub(super) fn any_overlap(&self, address: u64, end: u64) -> bool {
        let arenas = self.read_arenas();
        arenas
            .iter()
            .any(|a| a.guest_base() < end && a.guest_end() > address)
    }

    /// Exact-range arena for rematch, if present.
    pub(super) fn has_exact(&self, address: u64, size: usize) -> bool {
        let arenas = self.read_arenas();
        arenas.iter().any(|a| a.is_exact_range(address, size))
    }

    /// Insert a newly mapped arena (no overlap). Keeps sort order.
    pub(super) fn insert(&mut self, arena: MmapArena) -> Result<(), CpuError> {
        let base = arena.guest_base();
        let end = arena.guest_end();
        let mut arenas = self.write_arenas();
        // The overlap test is inlined rather than `self.any_overlap`: an `RwLock`
        // is not reentrant, so taking the read guard here would deadlock.
        if arenas
            .iter()
            .any(|a| a.guest_base() < end && a.guest_end() > base)
        {
            return Err(CpuError::Message(format!(
                "mmap arena overlap at {base:#x}+{:#x}",
                arena.size()
            )));
        }
        let pos = arenas
            .iter()
            .position(|a| a.guest_base() > base)
            .unwrap_or(arenas.len());
        arenas.insert(pos, arena);
        Ok(())
    }

    /// Map `[address, address + size)` from `file` (see
    /// [`MmapArena::new_from_file`]).
    pub(super) fn map_file(
        &mut self,
        address: u64,
        size: usize,
        file: &std::fs::File,
    ) -> Result<(), CpuError> {
        self.insert(MmapArena::new_from_file(address, size, file)?)
    }

    /// Map `[address, address + size)` as a borrowed view of `pages` at
    /// `offset` — one of the section's views, sharing its physical pages.
    pub(super) fn map_shared(
        &mut self,
        address: u64,
        size: usize,
        pages: &std::sync::Arc<SharedPages>,
        offset: usize,
    ) -> Result<(), CpuError> {
        let arena = MmapArena::new_borrowed(address, size, pages, offset)?;
        self.insert(arena)
    }

    /// Last host protection applied to the frame starting at `frame_guest`.
    ///
    /// `None` means "still at the `mmap` default (`PROT_READ | PROT_WRITE`)" —
    /// an absent cache entry is only ever written for a frame that was never
    /// tightened (see [`MmapArena::host_prot`]), so `None` is a positive answer,
    /// not "unknown". Used by `sync_host_protect` to decide whether a failed
    /// `mprotect` left a frame too tight for the guest (fatal) or merely lost
    /// defense-in-depth (harmless).
    ///
    /// Not keyed by an arena: the frame must lie inside one, so the arena is
    /// looked up from `frame_guest`.
    pub(super) fn frame_host_prot(&self, frame_guest: u64) -> Option<i32> {
        let arenas = self.read_arenas();
        let arena_index = Self::candidate_index(&arenas, frame_guest)?;
        let arena = arenas.get(arena_index)?;
        if !arena.contains_va(frame_guest) {
            return None;
        }
        arena.host_prot.get(&frame_guest).copied()
    }

    /// True when every host frame in `[address, end)` is at the `mmap` default
    /// (RW): never touched (absent from the per-frame cache) or explicitly RW.
    ///
    /// Answered per arena, not per frame: the per-frame cache on each
    /// [`MmapArena`] is only populated after a successful `mprotect`, so an
    /// arena with an empty cache has never had a frame tightened and *all* of
    /// its frames are still at the `mmap` default. A span over fresh arenas —
    /// the 512 MiB process heap + shadow at session init — is therefore
    /// answered in O(#arenas) instead of walking every 16 KiB host frame
    /// (32768 arena + hash lookups for the heap alone). Only arenas holding at
    /// least one cached frame fall back to the per-frame walk, restricted to
    /// the portion of the span they cover, so the answer stays exact once any
    /// frame was ever tightened (cached as non-RW): the fast path must then not
    /// skip, because the host mapping may still be tighter than RW.
    ///
    /// Any part of the span that no arena covers (unmapped head, tail, or gap)
    /// also answers `false`, so `sync_host_protect`'s fast path hands the span
    /// to its slow path — which skips unmapped VAs itself.
    ///
    /// `host_ps` is the caller's cached host page size (`alloc::host_page_size`):
    /// frames are host-page sized, and asking `sysconf` here made the check a
    /// syscall per call.
    pub(super) fn span_all_frames_default_rw(&self, address: u64, end: u64, host_ps: u64) -> bool {
        if end <= address {
            return true;
        }
        let default_host_prot = libc::PROT_READ | libc::PROT_WRITE;
        if host_ps == 0 {
            return false;
        }
        // One guard for the whole walk: it only reads arena bounds and per-frame
        // caches, never mutates (the old per-frame path re-took this guard for
        // every 16 KiB frame — part of the measured 0.44 ms).
        let arenas = self.read_arenas();
        // Largest arena base ≤ `address`: arenas before it end at or below that
        // base, so none of them can cover `address`. `None` means nothing maps
        // at or below `address` — the span starts unmapped.
        let mut idx = match Self::candidate_index(&arenas, address) {
            None => return false,
            Some(i) => i,
        };
        let mut va = address;
        while va < end {
            let Some(arena) = arenas.get(idx) else {
                return false; // no arena left: the tail of the span is unmapped
            };
            idx = idx.saturating_add(1);
            let base = arena.guest_base();
            let arena_end = arena.guest_end();
            if arena_end <= va {
                continue; // the candidate arena ends before the span: try the next
            }
            if base > va {
                return false; // gap `[va, min(base, end))` is unmapped
            }
            // The arena covers `[va, min(end, arena_end))`. With an empty cache
            // every frame of it is default RW — the portion is answered without
            // touching any frame.
            if !arena.host_prot.is_empty() {
                let scan_end = arena_end.min(end);
                let mut frame_guest_va = va;
                while frame_guest_va < scan_end {
                    let frame_offset = frame_guest_va - base;
                    let frame_guest = base.saturating_add(align_down(frame_offset, host_ps));
                    if arena
                        .host_prot
                        .get(&frame_guest)
                        .copied()
                        .unwrap_or(default_host_prot)
                        != default_host_prot
                    {
                        return false;
                    }
                    let next = frame_guest.saturating_add(host_ps);
                    if next <= frame_guest_va {
                        return false;
                    }
                    frame_guest_va = next;
                }
            }
            va = arena_end.min(end);
        }
        true
    }

    /// Host base of page `page_key` if mapped in some arena.
    pub(super) fn page_data_ptr(&self, pkey: u64) -> Option<*mut u8> {
        let va = pkey.saturating_mul(PAGE_SIZE);
        let arena = self.find_va(va)?;
        if arena.host().is_null() {
            return None;
        }
        let arena_offset = usize::try_from(va.saturating_sub(arena.guest_base())).ok()?;
        if arena_offset >= arena.size() {
            return None;
        }
        Some(unsafe { arena.host().add(arena_offset) })
    }

    /// Host base of the arena that contains `va` (arena start), if any.
    pub(super) fn arena_host_base_for_va(&self, va: u64) -> Option<u64> {
        let a = self.find_va(va)?;
        if a.host().is_null() {
            return None;
        }
        // Host pointers fit in u64 on supported targets (64-bit).
        // `From<usize> for u64` is absent on 64-bit targets (blanket-impl conflict),
        // so go through `try_from` — infallible at runtime on all current targets.
        u64::try_from(a.host().addr()).ok()
    }

    /// The whole arena containing `va`, if any.
    pub(super) fn host_extent(&self, va: u64) -> Option<HostExtent> {
        let arenas = self.read_arenas();
        let a = arenas.get(Self::candidate_index(&arenas, va)?)?;
        (a.contains_va(va) && !a.host.is_null()).then(|| HostExtent {
            base: a.host.addr(),
            size: a.size,
            serial: a.serial,
        })
    }

    /// How many bytes of `ranges` (sorted) are in RAM, in whole host pages.
    pub(super) fn resident_bytes(&self, ranges: &[(u64, u64)]) -> u64 {
        let arenas = self.read_arenas();
        let page = crate::mem::alloc::host_page_size();
        let mut pages = 0;
        // Host address the pages below which are counted: two ranges can share
        // a host page.
        let mut counted = 0_usize;
        for &(from, to) in ranges {
            let mut at = from;
            while at < to {
                let found = Self::candidate_index(&arenas, at).and_then(|index| arenas.get(index));
                let Some(arena) = found.filter(|arena| arena.contains_va(at)) else {
                    break;
                };
                let end = to.min(arena.guest_end());
                let host = |va: u64| {
                    let offset = usize::try_from(va - arena.guest_base()).unwrap_or(0);
                    arena.host().addr() + offset
                };
                // An arena starts and ends on a host page.
                let first = (host(at) / page * page).max(counted);
                let last = host(end).next_multiple_of(page);
                if !arena.host().is_null() && first < last {
                    let base = arena.host().with_addr(first);
                    // SAFETY: the pages are inside the arena, which stays mapped
                    // while the set is borrowed.
                    let states = unsafe { resident_pages(base, last - first) };
                    pages += states
                        .iter()
                        .flatten()
                        .filter(|state| **state & INCORE != 0)
                        .count();
                }
                counted = last;
                at = end;
            }
        }
        u64::try_from(pages * page).unwrap_or(0)
    }

    /// Guest base of the arena containing `va`, if any.
    pub(super) fn arena_guest_base_for_va(&self, va: u64) -> Option<u64> {
        Some(self.find_va(va)?.guest_base())
    }

    /// Host pointer for writing at guest `address` (lock-free data-plane path).
    ///
    /// Returns `None` when the VA is unmapped or the arena host pointer is null.
    /// The returned pointer is valid only while the arena is alive (generation
    /// unchanged); caller must pair with a generation check to guard against
    /// concurrent `munmap` via `VirtualFree(MEM_RELEASE)`.
    /// Caller must validate `address + len` fits within one page before using
    /// this pointer for a multi-byte write (pages within one arena are contiguous,
    /// but cross-page writes need multiple resolves).
    #[inline]
    pub(super) fn write_ptr(&self, address: u64) -> Option<*mut u8> {
        let arena = self.find_va(address)?;
        if arena.host().is_null() {
            return None;
        }
        let arena_offset = address.saturating_sub(arena.guest_base());
        let off_usize = usize::try_from(arena_offset).ok()?;
        if off_usize >= arena.size() {
            return None;
        }
        Some(unsafe { arena.host().add(off_usize) })
    }

    /// Read `bytes.len()` from guest `address` into `bytes` (may span arenas page-wise).
    pub(super) fn read(&self, address: u64, bytes: &mut [u8]) -> Result<(), CpuError> {
        if bytes.is_empty() {
            return Ok(());
        }
        let mut offset = 0_usize;
        let mut va = address;
        while offset < bytes.len() {
            let page_off = usize::try_from(va & (PAGE_SIZE - 1))
                .map_err(|_| CpuError::Message("page offset does not fit usize".into()))?;
            let arena = self
                .find_va(va)
                .ok_or_else(|| CpuError::Message(format!("mem_read unmapped {va:#x}")))?;
            // SAFETY: the mapping outlives the copy below — a `munmap` needs the
            // writer's exclusive borrow, which the generation re-check in
            // `read_attempt` guards (`DataAccess::Retry`), and the length is the
            // arena's own size.
            let slice = unsafe { std::slice::from_raw_parts(arena.host(), arena.size()) };
            let arena_off = usize::try_from(va.saturating_sub(arena.guest_base()))
                .map_err(|_| CpuError::Message("arena offset does not fit usize".into()))?;
            let room_in_page = PAGE_SIZE_USIZE.saturating_sub(page_off);
            let room_in_arena = arena.size().saturating_sub(arena_off);
            let remaining = bytes.len().saturating_sub(offset);
            let chunk = room_in_page.min(room_in_arena).min(remaining);
            if chunk == 0 {
                return Err(CpuError::Message(format!("mem_read unmapped {va:#x}")));
            }
            let src = slice
                .get(arena_off..arena_off.saturating_add(chunk))
                .ok_or_else(|| CpuError::Message("mem_read arena OOB".into()))?;
            let dst = bytes
                .get_mut(offset..offset.saturating_add(chunk))
                .ok_or_else(|| CpuError::Message("mem_read slice OOB".into()))?;
            dst.copy_from_slice(src);
            offset = offset.saturating_add(chunk);
            va = va.saturating_add(u64::try_from(chunk).unwrap_or(0));
        }
        Ok(())
    }

    /// Write `bytes` at guest `address`.
    pub(super) fn write(&mut self, address: u64, bytes: &[u8]) -> Result<(), CpuError> {
        if bytes.is_empty() {
            return Ok(());
        }
        let mut offset = 0_usize;
        let mut va = address;
        while offset < bytes.len() {
            let page_off = usize::try_from(va & (PAGE_SIZE - 1))
                .map_err(|_| CpuError::Message("page offset does not fit usize".into()))?;
            // Split borrow: locate index then mutably borrow. The guard is
            // re-taken per page (not held across the call) so a long write never
            // blocks the data path of another guest thread for its whole span.
            let mut arenas = self.write_arenas();
            let arena_index = Self::candidate_index(&arenas, va)
                .ok_or_else(|| CpuError::Message(format!("mem_write unmapped {va:#x}")))?;
            let arena = arenas
                .get_mut(arena_index)
                .ok_or_else(|| CpuError::Message(format!("mem_write unmapped {va:#x}")))?;
            if !arena.contains_va(va) {
                return Err(CpuError::Message(format!("mem_write unmapped {va:#x}")));
            }
            let arena_off = usize::try_from(va.saturating_sub(arena.guest_base()))
                .map_err(|_| CpuError::Message("arena offset does not fit usize".into()))?;
            let room_in_page = PAGE_SIZE_USIZE.saturating_sub(page_off);
            let room_in_arena = arena.size().saturating_sub(arena_off);
            let remaining = bytes.len().saturating_sub(offset);
            let chunk = room_in_page.min(room_in_arena).min(remaining);
            if chunk == 0 {
                return Err(CpuError::Message(format!("mem_write unmapped {va:#x}")));
            }
            let src = bytes
                .get(offset..offset.saturating_add(chunk))
                .ok_or_else(|| CpuError::Message("mem_write slice OOB".into()))?;
            // SAFETY: exclusive borrow of this arena for the write.
            let slice = unsafe { arena.as_slice_mut() };
            let dst = slice
                .get_mut(arena_off..arena_off.saturating_add(chunk))
                .ok_or_else(|| CpuError::Message("mem_write arena OOB".into()))?;
            dst.copy_from_slice(src);
            offset = offset.saturating_add(chunk);
            va = va.saturating_add(u64::try_from(chunk).unwrap_or(0));
        }
        Ok(())
    }

    /// Map `[address, end)` as arena(s), matching HashMap page semantics:
    /// - exact rematch → reuse the arena, keep data;
    /// - already-mapped pages → leave them in their arena, add the rest;
    /// - unmapped runs → new contiguous arenas (coalesced).
    ///
    /// Conflicting remaps that would need to split an existing larger arena
    /// are not supported: if a page is mapped, it stays in its arena.
    ///
    /// `_perms` is accepted and ignored: arenas never stored rights, so a remap
    /// has nothing to update. The parameter stays for the
    /// [`crate::mem::backend::GuestMemBackend::map`] signature.
    pub(super) fn map_range(
        &mut self,
        address: u64,
        end: u64,
        size: usize,
        _perms: u32,
    ) -> Result<(), CpuError> {
        if address == end {
            return Ok(());
        }
        if self.has_exact(address, size) {
            return Ok(());
        }

        // Fast path: entire range is fresh (no overlapping arena).
        // Avoids O(n_pages) page-by-page walk for freshly-mapped regions.
        // During session init, 17+ regions are mapped — the slow path would
        // iterate every page for the 512 MiB heap and shadow (~530K
        // page iterations total).
        if !self.any_overlap(address, end) {
            let arena = MmapArena::new_mapping(address, size)?;
            self.insert(arena)?;
            return Ok(());
        }

        // Second pass: map contiguous unmapped runs as new arenas.
        let mut run_start: Option<u64> = None;
        let mut page_va = address;
        while page_va < end {
            let mapped = self.find_va(page_va).is_some();
            if mapped {
                if let Some(start) = run_start.take() {
                    let run_size = usize::try_from(page_va.saturating_sub(start))
                        .map_err(|_| CpuError::Message("mmap arena run size overflow".into()))?;
                    if run_size > 0 {
                        let arena = MmapArena::new_mapping(start, run_size)?;
                        self.insert(arena)?;
                    }
                }
            } else if run_start.is_none() {
                run_start = Some(page_va);
            }
            page_va = page_va.saturating_add(PAGE_SIZE);
        }
        if let Some(start) = run_start {
            let run_size = usize::try_from(end.saturating_sub(start))
                .map_err(|_| CpuError::Message("mmap arena run size overflow".into()))?;
            if run_size > 0 {
                let arena = MmapArena::new_mapping(start, run_size)?;
                self.insert(arena)?;
            }
        }
        Ok(())
    }

    /// Drop the arena that exactly covers `[address, address+size)` (MEM_RELEASE).
    ///
    /// No-op if no exact match (partial ranges must not munmap sibling pages).
    pub(super) fn unmap_exact(&mut self, address: u64, size: usize) {
        let mut arenas = self.write_arenas();
        if let Some(i) = arenas.iter().position(|a| a.is_exact_range(address, size)) {
            // Drop runs munmap via `MmapArena::Drop`.
            let serial = arenas.remove(i).serial;
            drop(arenas);
            self.removed += 1;
            if self.lately_removed.len() == REMOVED_KEPT {
                self.lately_removed.pop_front();
            }
            self.lately_removed.push_back(serial);
        }
    }

    /// Optional host `mprotect` for guest range covered by an arena.
    ///
    /// `address`/`size` must be host-page aligned relative to the arena host
    /// base when tightening; if the range is not fully inside one arena, this
    /// is a no-op success (SPC still enforces guest rights).
    ///
    /// `host_ps` is the caller's cached host page size: the frame cache is keyed
    /// by host frames, and this runs once per coalesced run of them, so the value
    /// must not be re-derived with a syscall here.
    pub(super) fn mprotect_guest_range(
        &mut self,
        address: u64,
        size: usize,
        prot: i32,
        host_ps: usize,
    ) -> Result<(), ()> {
        if size == 0 || host_ps == 0 {
            return Ok(());
        }
        // One guard for the whole body: it reads the arena bounds and writes the
        // per-frame `host_prot` cache, and holding it keeps the two consistent.
        let mut arenas = self.write_arenas();
        let Some(i) = Self::candidate_index(&arenas, address) else {
            return Ok(());
        };
        let Some(arena) = arenas.get_mut(i) else {
            return Ok(());
        };
        if !arena.contains_va(address) {
            return Ok(());
        }
        let end = address.saturating_add(u64::try_from(size).unwrap_or(0));
        if end > arena.guest_end() || address < arena.guest_base() {
            // Span not fully inside this arena — leave host mapping alone.
            return Ok(());
        }
        if arena.host().is_null() {
            return Ok(());
        }
        // A section view's pages are mapped by every other view as well, so
        // narrowing them here would narrow them under those sessions (whose
        // stage-1 tables point at the same bytes). Guest rights are enforced in
        // software regardless; the host mapping only ever carries the union.
        if arena.is_borrowed() {
            return Ok(());
        }
        let arena_offset = address.saturating_sub(arena.guest_base());
        let arena_offset_usize = usize::try_from(arena_offset).map_err(|_| ())?;
        // Host base is host-page aligned; require offset multiple of host page size.
        if !arena_offset_usize.is_multiple_of(host_ps) || !size.is_multiple_of(host_ps) {
            return Ok(()); // skip non-aligned (SPC remains the oracle)
        }
        if arena_offset_usize.saturating_add(size) > arena.size() {
            return Ok(());
        }
        // Skip the syscall when the run already carries the requested host
        // protection. Absent from the cache means the frame was never synced, so
        // it is still at the `mmap` default (RW) — an arena that has never
        // tightened anything therefore answers the default-prot run from one
        // `is_empty` test, and a freshly mapped arena pays zero syscalls, which
        // matters for the 512 MiB process heap + shadow at session init. A frame
        // that was ever tightened is always inserted, so "absent" is unambiguous.
        let mmap_default = libc::PROT_READ | libc::PROT_WRITE;
        if prot == mmap_default && arena.host_prot.is_empty() {
            return Ok(());
        }
        let host_ps_u64 = u64::try_from(host_ps).map_err(|_| ())?;
        if !arena.host_prot.is_empty()
            && run_already_at(&arena.host_prot, address, end, host_ps_u64, prot)
        {
            return Ok(());
        }
        // SAFETY: host came from mmap of arena.size; offset+size host-page aligned in arena.
        let mprotect_result =
            unsafe { libc::mprotect(arena.host().add(arena_offset_usize).cast(), size, prot) };
        if mprotect_result != 0 {
            return Err(()); // host state unchanged — retry on the next sync
        }
        // One successful call covers every frame of the run.
        let mut frame = address;
        while frame < end {
            arena.host_prot.insert(frame, prot);
            let Some(next) = frame.checked_add(host_ps_u64) else {
                break;
            };
            frame = next;
        }
        Ok(())
    }

    /// Release `[address, address+size)` back to the OS without munmap
    /// (MEM_DECOMMIT).
    ///
    /// The range must read back as zeros, and the pages should leave RSS. Both
    /// halves are needed on Darwin: `MADV_DONTNEED` only *deactivates* pages
    /// there (they keep their contents, so a test that reads a decommitted
    /// block back gets the old bytes), and `MADV_FREE_REUSABLE` — which does
    /// drop the footprint — leaves the contents undefined until reclaimed. The
    /// zeros are therefore written explicitly, and the advice is what frees.
    ///
    /// The bug this fixes is the advice alignment: it used the 4 KiB GUEST page
    /// while Darwin's host page is 16 KiB, so every `madvise` returned EINVAL,
    /// the error was discarded, and `MEM_DECOMMIT` never released anything on
    /// macOS — it only re-zeroed pages that stayed resident.
    pub(super) fn reclaim_host_maps(&mut self) -> usize {
        /// Small arenas are not worth two syscalls.
        const MIN_ARENA: usize = 1 << 20;
        let arenas = self.write_arenas();
        let mut cycled = 0_usize;
        for arena in arenas.iter() {
            // An arena with a tightened frame keeps per-frame protections the
            // blanket restore below would erase, and a section view's pages are
            // not this address space's to cycle.
            if arena.size < MIN_ARENA
                || arena.host.is_null()
                || arena.is_borrowed()
                || !arena.host_prot.is_empty()
            {
                continue;
            }
            let base = arena.host.cast::<libc::c_void>();
            // SAFETY: `base`/`size` are exactly this live arena's mapping, and
            // the caller holds the exclusive memory lock, so no host thread
            // dereferences it while it is PROT_NONE. Dropping the host mapping
            // is what removes the page's second footprint charge; the pages and
            // their contents stay with the hypervisor.
            #[allow(unsafe_code)]
            unsafe {
                if libc::mprotect(base, arena.size, libc::PROT_NONE) != 0 {
                    continue;
                }
                // Restoring the arena default (RW) cannot fail for a range we
                // just changed; if it somehow does, nothing safe remains.
                if libc::mprotect(base, arena.size, libc::PROT_READ | libc::PROT_WRITE) != 0 {
                    std::process::abort();
                }
            }
            cycled += arena.size;
        }
        cycled
    }

    /// Give the memory of a range back to the system. With `keep_zero` it reads
    /// as zero afterwards, without it as anything.
    ///
    /// Advice is not enough: `madvise` leaves pages that the VM maps too where
    /// they are, and says it worked. So the pages are replaced by new ones, which
    /// `apart` does at a moment when nothing else maps them. The caller has the
    /// set to itself.
    pub(super) fn discard_range(
        &self,
        address: u64,
        size: usize,
        keep_zero: bool,
        apart: Apart<'_>,
    ) -> Result<(), CpuError> {
        if size == 0 {
            return Ok(());
        }
        // The kernel's page, not the guest's 4 KiB granule.
        let host_page = u64::try_from(crate::mem::alloc::host_page_size())
            .unwrap_or(PAGE_SIZE)
            .max(PAGE_SIZE);
        let end = address
            .checked_add(u64::try_from(size).unwrap_or(0))
            .ok_or_else(|| CpuError::Message("decommit range overflow".into()))?;
        let whole = address.next_multiple_of(host_page)..(end & !(host_page - 1));
        let replaced = !whole.is_empty() && self.replace_pages(whole.clone(), host_page, apart);
        if keep_zero && replaced {
            self.zero_run(address, whole.start);
            self.zero_run(whole.end, end);
        } else if keep_zero {
            self.zero_run(address, end);
        }
        Ok(())
    }

    /// Put new, untouched pages in the place of the ones of `range` that hold
    /// memory. `false` when that is not possible or not worth it, and then the
    /// bytes are as they were.
    fn replace_pages(&self, range: Range<u64>, host_page: u64, apart: Apart<'_>) -> bool {
        /// Fewer pages in core than this cost less than replacing them.
        const WORTH_IT: usize = 4;
        let Some(arena) = self.find_va(range.start) else {
            return false;
        };
        if range.end > arena.guest_end() || arena.is_borrowed() || arena.from_file {
            return false;
        }
        let (Ok(offset), Ok(len)) = (
            usize::try_from(range.start - arena.guest_base()),
            usize::try_from(range.end - range.start),
        ) else {
            return false;
        };
        // SAFETY: the range is inside the arena, and both are host-page aligned.
        let Some(states) = (unsafe { resident_pages(arena.host().add(offset), len) }) else {
            return false;
        };
        let held = |state: &u8| state & (INCORE | PAGED_OUT) != 0;
        let (Some(first), Some(last)) =
            (states.iter().position(held), states.iter().rposition(held))
        else {
            return false;
        };
        if states.iter().filter(|state| held(state)).count() < WORTH_IT {
            return false;
        }
        let page = crate::mem::alloc::host_page_size();
        let (from, len) = (offset + first * page, (last + 1 - first) * page);
        let guest = range.start + first as u64 * host_page;
        let mut replaced = false;
        let pages = PagesApart {
            guest: guest..guest + len as u64,
            host: arena.host() as usize + from,
            arena: arena.serial,
        };
        apart(pages, &mut || {
            // SAFETY: the range is inside this arena, which is alive while the
            // set is borrowed; the caller lets nobody else into it, and nothing
            // keeps a reference to the bytes of guest memory.
            let new = unsafe {
                libc::mmap(
                    arena.host().add(from).cast(),
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_FIXED,
                    -1,
                    0,
                )
            };
            replaced = new != libc::MAP_FAILED;
        });
        replaced
    }

    /// Zero `[address, end)` in bulk.
    ///
    /// Best-effort, like the guest-page loop it replaces: an unmapped gap is
    /// skipped, because the software state already says Reserved and the host
    /// never had bytes there. One call per contiguous arena run, under one
    /// guard: the old form re-took the arena lock and copied 4 KiB at a time, so
    /// a 512 MiB `MEM_DECOMMIT` paid 131 072 lock round-trips to produce one
    /// memset per arena.
    ///
    /// A page nobody wrote is left alone — see [`zero_span`]. That is the
    /// difference between a decommit of untouched memory costing a syscall per
    /// host page and costing a write per page that was actually in core.
    fn zero_run(&self, address: u64, end: u64) {
        if end <= address {
            return;
        }
        let arenas = self.read_arenas();
        // The candidate for `address` is the last arena whose base is ≤ it; a
        // `None` means every arena starts above it, so start at the first.
        let from = Self::candidate_index(&arenas, address).unwrap_or(0);
        for arena in arenas.iter().skip(from) {
            let base = arena.guest_base();
            if base >= end {
                break;
            }
            let lo = base.max(address);
            let hi = arena.guest_end().min(end);
            let (Ok(offset), Ok(len)) = (
                usize::try_from(lo.saturating_sub(base)),
                usize::try_from(hi.saturating_sub(lo)),
            ) else {
                continue;
            };
            if len == 0 || arena.host().is_null() || offset.saturating_add(len) > arena.size() {
                continue;
            }
            // A section view is not this address space's memory to zero: the
            // bytes belong to the section (`MEM_DECOMMIT` on a view is a guest
            // bug Windows would refuse).
            if arena.is_borrowed() {
                continue;
            }
            // SAFETY: `[offset, offset+len)` lies inside this arena's live
            // mapping, and the guard keeps a concurrent `munmap` (which needs it
            // exclusively) out for the whole write.
            unsafe {
                zero_span(arena.host().add(offset), len);
            }
        }
    }
}

/// What [`resident_pages`] says of a page: in core, or (Darwin only, and libc
/// lacks it) compressed or swapped.
const INCORE: u8 = 0x1;
const PAGED_OUT: u8 = 0x20;

/// Zero `[ptr, ptr + len)` without touching pages that are still untouched
/// demand-zero memory.
///
/// `MEM_DECOMMIT` is overwhelmingly a guest giving back pages it never wrote, so
/// a plain `write_bytes` faults every one of them in and dirties it — exactly the
/// memory the decommit exists to get rid of. A 512 MiB commit then costs half a
/// gigabyte of first-touch faults to write zeros over bytes that already read as
/// zero. `mincore` names the host pages resident in core, and only those are
/// written: a page that is not in core reads as zero without being touched, so
/// the guest sees the same bytes either way, and `hv_vm_map` never sees a change.
///
/// The head and tail of the span are written only when the host page holding
/// them is resident, for the same reason — its absent bytes are zero too, and
/// faulting the page in for them is what the skip is for. If `mincore` fails,
/// the whole span is written instead: a stale byte in a resident page is worse
/// than a fault in a clean one.
///
/// # Safety
/// `[ptr, ptr + len)` must lie inside one live mapping the caller holds
/// exclusively.
unsafe fn zero_span(ptr: *mut u8, len: usize) {
    if ptr.is_null() || len == 0 {
        return;
    }
    #[cfg(unix)]
    {
        let page = crate::mem::alloc::host_page_size();
        let start = ptr.addr();
        let end = start.saturating_add(len);
        // The host pages the span touches, whole: `first` is at or before
        // `start` and never before the caller's mapping, because a mapping is
        // host-page aligned.
        let first = start & !(page - 1);
        let last = end.saturating_add(page - 1) & !(page - 1);
        // SAFETY: `first` is at or before `start` and no earlier than the
        // mapping's own base, which is host-page aligned.
        let base = unsafe { ptr.sub(start - first) };
        // The whole pages of the span go in one call. The pages at its ends have
        // bytes that are not the caller's to zero.
        let whole = start.next_multiple_of(page)..(end & !(page - 1));
        // SAFETY: `whole` is host-page aligned and inside the span.
        let zeroed =
            !whole.is_empty() && unsafe { zero_pages(ptr.add(whole.start - start), whole.len()) };
        // SAFETY: `base` is the host-page-aligned start of the pages `[base,
        // base + (last - first))`, all inside the caller's mapping.
        let Some(resident) = (unsafe { resident_pages(base, last - first) }) else {
            // SAFETY: the caller's mapping covers the span.
            unsafe { std::ptr::write_bytes(ptr, 0, len) };
            return;
        };
        for (index, &flags) in resident.iter().enumerate() {
            // The old bytes of a compressed page would survive the decommit if
            // INCORE alone decided.
            if flags & (INCORE | PAGED_OUT) == 0 {
                continue;
            }
            // Asked after `zero_pages`. What that does to a compressed page is
            // not documented, so one that is still there is written.
            if zeroed && flags & INCORE != 0 && whole.contains(&(first + index * page)) {
                continue;
            }
            let from = first.saturating_add(index.saturating_mul(page)).max(start);
            let to = first
                .saturating_add((index + 1).saturating_mul(page))
                .min(end);
            if to > from {
                // SAFETY: this host page is inside the caller's mapping.
                unsafe { std::ptr::write_bytes(ptr.add(from - start), 0, to - from) };
            }
        }
    }
    #[cfg(not(unix))]
    {
        // SAFETY: the caller's mapping covers the span.
        unsafe { std::ptr::write_bytes(ptr, 0, len) };
    }
}

/// Have the kernel zero `[base, base + len)`, which it does for the pages in
/// core only, and in a third of the time of writing them from here. `false` when
/// this system cannot.
///
/// # Safety
/// `base` and `len` must be host-page aligned, and `[base, base + len)` inside
/// one live mapping the caller holds exclusively.
#[cfg(unix)]
unsafe fn zero_pages(base: *mut u8, len: usize) -> bool {
    #[cfg(target_os = "macos")]
    {
        // `sys/mman.h`; libc lacks it.
        const MADV_ZERO: libc::c_int = 11;
        // SAFETY: the caller's contract.
        unsafe { libc::madvise(base.cast(), len, MADV_ZERO) == 0 }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (base, len);
        false
    }
}

/// One byte per host page of `[base, base + len)`, low bit set when the kernel
/// reports the page resident in core. `None` when it would not say.
///
/// # Safety
/// `base` must be host-page aligned and `[base, base + len)` mapped.
#[cfg(unix)]
unsafe fn resident_pages(base: *mut u8, len: usize) -> Option<Vec<u8>> {
    let pages = len.checked_div(crate::mem::alloc::host_page_size())?;
    if pages == 0 {
        return Some(Vec::new());
    }
    let mut vec = vec![0_u8; pages];
    // SAFETY: the range is mapped and page-aligned, and `vec` has one byte per
    // page of it, which is what `mincore` writes.
    let queried = unsafe {
        #[cfg(target_os = "macos")]
        {
            // Darwin declares the vector `*mut c_char` where Linux has `c_uchar`.
            libc::mincore(
                base.cast::<libc::c_void>().cast_const(),
                len,
                vec.as_mut_ptr().cast::<libc::c_char>(),
            )
        }
        #[cfg(not(target_os = "macos"))]
        {
            libc::mincore(base.cast::<libc::c_void>(), len, vec.as_mut_ptr())
        }
    };
    (queried == 0).then_some(vec)
}

/// True when every host frame of `[address, end)` already carries `prot`.
///
/// The per-frame form of this test is what `mprotect_guest_range` used to apply
/// to a single frame; widened to a run it lets a coalesced call skip a run that a
/// previous sync already set, which is the repeated-`VirtualProtect` case.
fn run_already_at(
    cache: &foldhash::HashMap<u64, i32>,
    address: u64,
    end: u64,
    host_ps: u64,
    prot: i32,
) -> bool {
    let default_host_prot = libc::PROT_READ | libc::PROT_WRITE;
    let mut frame = address;
    while frame < end {
        if cache.get(&frame).copied().unwrap_or(default_host_prot) != prot {
            return false;
        }
        let Some(next) = frame.checked_add(host_ps) else {
            return false;
        };
        frame = next;
    }
    true
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::as_conversions)]
mod tests {
    use super::super::backend::check_map_args;
    use super::*;

    /// Whoever looks after every release gets the serials, and whoever comes too
    /// late is told that some are missing.
    #[test]
    fn the_arenas_released_last_are_named() {
        let mut set = ArenaSet::new();
        let release = |set: &mut ArenaSet| {
            set.map_range(0x10_0000, 0x11_0000, 0x1_0000, 7)
                .expect("map");
            let serial = set.host_extent(0x10_0000).expect("mapped").serial;
            set.unmap_exact(0x10_0000, 0x1_0000);
            serial
        };
        let first = release(&mut set);
        let second = release(&mut set);
        let since = |set: &ArenaSet, seen| set.removed_since(seen).map(Iterator::collect);
        assert_eq!(since(&set, 0), Some(vec![first, second]));
        assert_eq!(since(&set, 1), Some(vec![second]));
        assert_eq!(since(&set, 2), Some(Vec::new()));
        for _ in 0..REMOVED_KEPT {
            release(&mut set);
        }
        assert_eq!(since(&set, 1), None);
        assert_eq!(since(&set, 2).map(|gone| gone.len()), Some(REMOVED_KEPT));
    }

    #[test]
    fn map_write_read_roundtrip() {
        let mut set = ArenaSet::new();
        let (addr, end) = check_map_args(0x10_0000, 0x3000).expect("args");
        set.map_range(addr, end, 0x3000, 7).expect("map");
        set.write(0x10_0ff0, &[1, 2, 3, 4, 5, 6, 7, 8])
            .expect("cross-page write");
        let mut buf = [0_u8; 8];
        set.read(0x10_0ff0, &mut buf).expect("read");
        assert_eq!(buf, [1, 2, 3, 4, 5, 6, 7, 8]);
        let page0_ptr = set.page_data_ptr(0x10_0000 >> 12).expect("p0");
        let page1_ptr = set.page_data_ptr(0x10_1000 >> 12).expect("p1");
        assert_eq!(page1_ptr as usize - page0_ptr as usize, PAGE_SIZE_USIZE);
    }

    /// `MEM_DECOMMIT` must read back as zeros for the WHOLE range, including
    /// the partial host pages at the edges that are zeroed by hand rather than
    /// advised away — and it must not leave the pages resident.
    #[test]
    fn decommit_zeroes_the_whole_range_including_partial_host_pages() {
        let mut set = ArenaSet::new();
        let (addr, end) = check_map_args(0x60_0000, 0x40_0000).expect("args");
        set.map_range(addr, end, 0x40_0000, 7).expect("map");
        set.write(0x60_0000, &[0xAB; 0x40_0000])
            .expect("dirty pages");

        // Deliberately NOT host-page aligned at either end.
        let start: u64 = 0x60_1234;
        let size: u64 = 0x30_0000;
        set.discard_range(
            start,
            usize::try_from(size).expect("size"),
            true,
            &mut |_, replace| replace(),
        )
        .expect("decommit");
        // Nothing left but the pages the range shares with its neighbours.
        let ps = usize::try_from(test_host_page_size()).expect("ps");
        let kept = resident_pages(&set, 0x60_0000, 0x40_0000);
        let gone = kept.iter().filter(|held| !**held).count();
        assert_eq!(gone, 0x30_0000 / ps - 1);

        let mut buf = [0_u8; 16];
        for probe in [start, start + 0x1000, start + (size / 2), start + size - 16] {
            set.read(probe, &mut buf).expect("read after decommit");
            assert_eq!(buf, [0_u8; 16], "decommitted bytes must read as zero");
        }
        // Bytes outside the range keep their content.
        set.read(0x60_0000, &mut buf).expect("read before range");
        assert_eq!(buf, [0xAB_u8; 16], "bytes outside the range are untouched");
    }

    /// Which host pages of the arena starting at `va` the kernel reports
    /// resident: the same question `zero_span` asks, so a test can say that a
    /// page was never faulted in.
    fn resident_pages(set: &ArenaSet, va: u64, size: usize) -> Vec<bool> {
        let base = set.arena_host_base_for_va(va).expect("arena host base");
        let ptr =
            std::ptr::with_exposed_provenance::<u8>(usize::try_from(base).expect("host base"));
        let ps = usize::try_from(test_host_page_size()).expect("ps");
        let mut vec = vec![0_u8; size / ps];
        #[allow(clippy::as_conversions)]
        let queried = unsafe {
            #[cfg(target_os = "macos")]
            {
                libc::mincore(
                    ptr.cast::<libc::c_void>(),
                    size,
                    vec.as_mut_ptr().cast::<libc::c_char>(),
                )
            }
            #[cfg(not(target_os = "macos"))]
            {
                libc::mincore(ptr.cast::<libc::c_void>(), size, vec.as_mut_ptr())
            }
        };
        assert_eq!(queried, 0, "mincore");
        vec.iter().map(|flags| flags & 1 == 1).collect()
    }

    /// A decommit of memory the guest never wrote must not fault it in: an
    /// absent page already reads as zero, so writing it is how a freed heap
    /// turns into a first-touch fault per host page.
    #[test]
    fn decommitting_leaves_untouched_pages_out_of_core() {
        let mut set = ArenaSet::new();
        let ps = usize::try_from(test_host_page_size()).expect("ps");
        let size = 4 * ps;
        let (addr, end) = check_map_args(0x80_0000, size).expect("args");
        set.map_range(addr, end, size, 7).expect("map");
        // The first host page and the last are written; the two between them
        // never are.
        set.write(addr, &[0xCD; 8]).expect("dirty head");
        let tail = addr + u64::try_from(3 * ps).expect("offset");
        set.write(tail, &[0xCD; 8]).expect("dirty tail");
        let before = resident_pages(&set, addr, size);
        assert_eq!(
            before,
            [true, false, false, true],
            "only the two written pages are in core"
        );

        set.zero_run(addr, end);

        // Before any read: reading an untouched page maps it, which is exactly
        // what the skip is there to avoid and would hide here.
        assert_eq!(
            resident_pages(&set, addr, size),
            before,
            "the untouched pages were never faulted in"
        );
        let mut buf = [0_u8; 8];
        for probe in [addr, tail] {
            set.read(probe, &mut buf).expect("read resident page");
            assert_eq!(buf, [0_u8; 8], "a resident page is zeroed");
        }
        let untouched = addr + u64::try_from(ps).expect("offset");
        set.read(untouched, &mut buf).expect("read untouched page");
        assert_eq!(buf, [0_u8; 8], "an untouched page reads as zero");
    }

    /// A decommit that starts and ends inside a host page still zeroes exactly
    /// the bytes it names, and nothing on either side of them.
    #[test]
    fn decommitting_zeroes_partial_host_page_edges() {
        let mut set = ArenaSet::new();
        let ps = usize::try_from(test_host_page_size()).expect("ps");
        let size = 2 * ps;
        let (addr, end) = check_map_args(0x90_0000, size).expect("args");
        set.map_range(addr, end, size, 7).expect("map");
        set.write(addr, &vec![0xAB; size])
            .expect("dirty both pages");

        // Deliberately NOT host-page aligned at either end.
        let start = addr + 0x123;
        let stop = addr + u64::try_from(ps + 0x456).expect("stop");
        set.zero_run(start, stop);

        let mut buf = [0_u8; 1];
        for probe in [start, addr + 0x1000, stop - 1] {
            set.read(probe, &mut buf).expect("read inside");
            assert_eq!(buf, [0], "{probe:#x} is inside the range");
        }
        for probe in [start - 1, stop] {
            set.read(probe, &mut buf).expect("read outside");
            assert_eq!(buf, [0xAB], "{probe:#x} is outside the range");
        }
    }

    /// An exact remap reuses the existing arena (no second mapping, data kept).
    #[test]
    fn exact_rematch_reuses_single_arena() {
        let mut set = ArenaSet::new();
        let (addr, end) = check_map_args(0x20_0000, 0x1000).expect("args");
        set.map_range(addr, end, 0x1000, 7).expect("map");
        set.write(0x20_0010, &[0x22, 0x33]).expect("write");
        set.map_range(addr, end, 0x1000, 5).expect("remap");
        assert_eq!(set.arena_count(), 1);
        let mut buf = [0_u8; 2];
        set.read(0x20_0010, &mut buf).expect("read");
        assert_eq!(buf, [0x22, 0x33]);
    }

    #[test]
    fn partial_remap_extends_without_losing_data() {
        let mut set = ArenaSet::new();
        let (a, e) = check_map_args(0x30_0000, 0x1000).expect("args");
        set.map_range(a, e, 0x1000, 7).expect("map");
        set.write(0x30_0010, &[0x11, 0x22]).expect("write");
        // Overlapping map that also covers a new page: keep old, add new.
        let (a2, e2) = check_map_args(0x30_0000, 0x2000).expect("args2");
        set.map_range(a2, e2, 0x2000, 5).expect("extend");
        let mut buf = [0_u8; 2];
        set.read(0x30_0010, &mut buf).expect("read");
        assert_eq!(buf, [0x11, 0x22]);
        assert!(set.page_data_ptr(0x30_1000 >> 12).is_some());
    }

    #[test]
    fn high_va_arena() {
        let mut set = ArenaSet::new();
        let base = 0x0000_7fff_0000_0000_u64;
        let (addr, end) = check_map_args(base, 0x1000).expect("args");
        set.map_range(addr, end, 0x1000, 7).expect("map high");
        assert!(set.page_data_ptr(base >> 12).is_some());
    }

    /// Host page size, sized like `span_all_frames_default_rw` uses it: frames
    /// are anchored at each arena's guest base, so `mprotect_guest_range` only
    /// tightens offsets that are multiples of this.
    fn test_host_page_size() -> u64 {
        let n = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if n > 0 {
            u64::try_from(n).unwrap_or(0x1000)
        } else {
            0x1000
        }
    }

    /// Tightening one host frame flips exactly the spans that cover it; a
    /// span stopping short of the frame stays true, and widening the frame
    /// back to RW (cache keeps the widened entry) answers true again.
    #[test]
    fn tightened_frame_flips_only_spans_covering_it() {
        let mut set = ArenaSet::new();
        let host_ps = test_host_page_size();
        let size = usize::try_from(4 * host_ps).expect("size");
        let (a, e) = check_map_args(0x40_0000, size).expect("args");
        set.map_range(a, e, size, 7).expect("map");
        assert!(set.span_all_frames_default_rw(a, e, host_ps));
        assert!(set.span_all_frames_default_rw(a, a, host_ps), "empty span");

        let frame = a + host_ps; // second host frame of the arena
        let ps = usize::try_from(host_ps).expect("ps");
        set.mprotect_guest_range(frame, ps, libc::PROT_READ, ps)
            .expect("tighten");
        assert!(!set.span_all_frames_default_rw(a, e, host_ps));
        assert!(set.span_all_frames_default_rw(a, frame, host_ps));
        assert!(!set.span_all_frames_default_rw(frame, e, host_ps));

        set.mprotect_guest_range(frame, ps, libc::PROT_READ | libc::PROT_WRITE, ps)
            .expect("widen");
        assert!(set.span_all_frames_default_rw(a, e, host_ps));
    }

    /// A span covering several arenas is answered per arena: fresh arenas
    /// (empty caches) cost no per-frame walk, one tightened frame anywhere in
    /// the span turns the whole-span answer false, and untouched sibling
    /// arenas stay true on their own.
    #[test]
    fn multi_arena_span_answers_per_arena_cache() {
        let mut set = ArenaSet::new();
        let host_ps = test_host_page_size();
        let size = usize::try_from(2 * host_ps).expect("size");
        let (a1, e1) = check_map_args(0x50_0000, size).expect("args1");
        set.map_range(a1, e1, size, 7).expect("map1");
        let (a2, e2) = check_map_args(e1, size).expect("args2"); // adjacent
        set.map_range(a2, e2, size, 7).expect("map2");
        assert_eq!(set.arena_count(), 2);
        assert!(set.span_all_frames_default_rw(a1, e2, host_ps));

        let ps = usize::try_from(host_ps).expect("ps");
        set.mprotect_guest_range(a1, ps, libc::PROT_READ, ps)
            .expect("tighten");
        assert!(!set.span_all_frames_default_rw(a1, e2, host_ps));
        assert!(set.span_all_frames_default_rw(a2, e2, host_ps));
        assert!(set.span_all_frames_default_rw(a1 + host_ps, e1, host_ps));
    }

    /// Unmapped VAs are not "default RW": a span with an unmapped head, tail,
    /// or gap must answer false so the caller takes its slow path.
    #[test]
    fn spans_over_unmapped_vas_answer_false() {
        let mut set = ArenaSet::new();
        let host_ps = test_host_page_size();
        let (a1, e1) = check_map_args(0x60_0000, 0x1000).expect("args1");
        set.map_range(a1, e1, 0x1000, 7).expect("map1");
        let (a2, e2) = check_map_args(0x70_0000, 0x1000).expect("args2");
        set.map_range(a2, e2, 0x1000, 7).expect("map2");
        assert!(set.span_all_frames_default_rw(a1, e1, host_ps));
        assert!(set.span_all_frames_default_rw(a2, e2, host_ps));
        assert!(
            !set.span_all_frames_default_rw(a1, e2, host_ps),
            "gap between arenas"
        );
        assert!(
            !set.span_all_frames_default_rw(e1, a2, host_ps),
            "inside the gap"
        );
        assert!(
            !set.span_all_frames_default_rw(a1 - 0x1000, e1, host_ps),
            "unmapped head"
        );
        assert!(
            !set.span_all_frames_default_rw(a2, e2 + 0x1000, host_ps),
            "unmapped tail"
        );
    }
}
