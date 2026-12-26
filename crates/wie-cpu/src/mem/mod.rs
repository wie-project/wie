//! Guest virtual memory shared by every backend (x86-64 only).
//!
//! Sole storage path: contiguous anonymous **mmap arenas** ([`MmapArenaBackend`]).
//! Soft translate only (guest VA ≠ host VA). Layout:
//! - [`GuestMemBackend`] — storage trait (mmap arena implements it)
//! - [`MmapArenaBackend`] — every map → one demand-zero arena
//! - [`RegionTable`] — named layout ranges (`host_base` filled from arenas)
//! - [`PageMap`] / [`protect`] — Windows page state + software permission checks
//! - [`GuestMemory`] — facade used by iced/VM (SPC on read/write/fetch)

#![allow(unsafe_code)]

use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, Ordering};

mod alloc;
mod arena;
mod backend;
mod map;
mod mmap_arena;
mod pagemap;
pub mod protect;
mod region;
mod rw;
mod shared;
mod usage;
mod va_history;
mod vad;

#[cfg(test)]
mod tests;

pub(crate) use arena::{Apart, PagesApart};
pub use backend::{GuestMemBackend, PAGE_SIZE, PAGE_SIZE_USIZE};
pub use mmap_arena::MmapArenaBackend;
pub use pagemap::{PageMap, PageRun, PageState};
pub use region::{GuestRegion, RegionKind, RegionTable};
pub use shared::SharedPages;
pub use usage::{count_for, guest_bytes};
pub use va_history::{
    VaEvent, VaOp, recent as va_history_recent, records_for_page as va_records_for_page,
};
pub(super) use vad::va_error;
pub use vad::{
    ERROR_INVALID_ADDRESS, ERROR_INVALID_PARAMETER, ERROR_NOT_ENOUGH_MEMORY,
    GUEST_ALLOC_GRANULARITY, MEM_COMMIT, MEM_DECOMMIT, MEM_FREE, MEM_IMAGE, MEM_MAPPED,
    MEM_PRIVATE, MEM_RELEASE, MEM_RESERVE, MemType, VadNode, VadTable, align_down, align_up,
    win32_from_cpu_error,
};

/// Source of [`GuestMemory::space_id`]. One process can hold several address
/// spaces (a test binary runs many sessions; the VM harness builds one per run),
/// and none of them may look like another once its `generation` matches.
static NEXT_SPACE_ID: AtomicU64 = AtomicU64::new(1);

/// `MEMORY_BASIC_INFORMATION` (x64 layout, 48 bytes) for `VirtualQuery`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MemoryBasicInformation {
    /// Start of the homogeneous run containing the query address.
    pub base_address: u64,
    /// Allocation base (`0` when free).
    pub allocation_base: u64,
    /// Protect at reserve / create time (`0` when free).
    pub allocation_protect: u32,
    /// Bytes from [`Self::base_address`] to the end of the homogeneous run.
    pub region_size: u64,
    /// `MEM_COMMIT` / `MEM_RESERVE` / `MEM_FREE`.
    pub state: u32,
    /// Page protect when committed; otherwise `0`.
    pub protect: u32,
    /// `MEM_PRIVATE` / `MEM_IMAGE` / `0` when free.
    pub type_: u32,
}

impl MemoryBasicInformation {
    /// Pack into the 48-byte guest `MEMORY_BASIC_INFORMATION` layout (x64).
    #[must_use]
    pub fn to_bytes(self) -> [u8; 48] {
        let mut bytes = [0_u8; 48];
        bytes[0..8].copy_from_slice(&self.base_address.to_le_bytes());
        bytes[8..16].copy_from_slice(&self.allocation_base.to_le_bytes());
        bytes[16..20].copy_from_slice(&self.allocation_protect.to_le_bytes());
        // 20..24: padding / PartitionId
        bytes[24..32].copy_from_slice(&self.region_size.to_le_bytes());
        bytes[32..36].copy_from_slice(&self.state.to_le_bytes());
        bytes[36..40].copy_from_slice(&self.protect.to_le_bytes());
        bytes[40..44].copy_from_slice(&self.type_.to_le_bytes());
        // 44..48: padding
        bytes
    }
}

#[cfg(test)]
use backend::page_key;

/// Direct-mapped fast TLB: TLB[guest_page] = host_base + offset, single
/// bounds check. Direct-mapped, 4096 entries, tag = guest_page. Fallback is
/// the region/page walk. Invalidated on `bump_generation`.
const FAST_TLB_SIZE: usize = 4096;
const FAST_TLB_MASK: usize = FAST_TLB_SIZE - 1;
const FAST_TLB_EMPTY: u64 = u64::MAX;

#[derive(Clone, Copy)]
struct FastTlbSlot {
    page_key: u64,
    host_u64: u64,
    tlbg: u64,
    allow_r: bool,
    allow_w: bool,
}

impl Default for FastTlbSlot {
    fn default() -> Self {
        Self {
            page_key: FAST_TLB_EMPTY,
            host_u64: 0,
            tlbg: 0,
            allow_r: false,
            allow_w: false,
        }
    }
}

struct FastTlb {
    slots: Vec<FastTlbSlot>,
}

impl FastTlb {
    fn new() -> Self {
        Self {
            slots: vec![FastTlbSlot::default(); FAST_TLB_SIZE],
        }
    }

    #[inline]
    fn idx(page_key: u64) -> usize {
        (page_key as usize) & FAST_TLB_MASK
    }

    #[inline]
    fn lookup(&self, page_key: u64, current_generation: u64) -> Option<PageTlbEntry> {
        let slot = &self.slots[Self::idx(page_key)];
        if slot.page_key == page_key && slot.tlbg == current_generation {
            // Single bounds check: slot tag == page_key already validated.
            let host = slot.host_u64 as *mut u8;
            if host.is_null() {
                return None;
            }
            Some(PageTlbEntry {
                host,
                allow_r: slot.allow_r,
                allow_w: slot.allow_w,
                generation: slot.tlbg,
            })
        } else {
            None
        }
    }

    #[inline]
    fn insert(&mut self, page_key: u64, entry: PageTlbEntry) {
        let idx = Self::idx(page_key);
        if let Some(slot) = self.slots.get_mut(idx) {
            slot.page_key = page_key;
            slot.host_u64 = entry.host as u64;
            slot.tlbg = entry.generation;
            slot.allow_r = entry.allow_r;
            slot.allow_w = entry.allow_w;
        }
    }
}

/// See [`GuestMemory::usage`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemoryUsage {
    /// Bytes committed.
    pub committed: u64,
    /// Bytes of them in RAM, in whole host pages.
    pub resident: u64,
}

/// Guest memory: mmap arenas + region registry + software page map (SPC).
///
/// Storage is always [`MmapArenaBackend`]. Permission enforcement lives here
/// (not inside the backend) so SPC is the sole correctness plane.
pub struct GuestMemory {
    backend: MmapArenaBackend,
    regions: RegionTable,
    pages: PageMap,
    vad: VadTable,
    /// Process-unique identity of this address space.
    ///
    /// [`Self::generation`] alone cannot key anything outside this instance: it
    /// starts at 0 and counts mapping changes, so two sessions that map the same
    /// image reach the *same* generation. A cache that outlives one engine (the
    /// per-thread iced decode cache is the one that does) must tag entries with
    /// both, or it serves the previous session's instructions for the new
    /// session's code at the same guest VA.
    space_id: u64,
    /// Bumped when protect/commit/release change; the fast TLB flushes on it.
    ///
    /// `AtomicU64` so concurrent readers can observe generation with
    /// acquire loads while structural writers bump under the process map lock.
    generation: AtomicU64,
    /// Fast direct-mapped TLB: TLB[guest_page] = host_base, single array
    /// lookup, fallback to region walk on miss. Invalidated on generation bump.
    fast_tlb: RwLock<FastTlb>,
}

impl Default for GuestMemory {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for GuestMemory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GuestMemory")
            .field("backend", &self.backend.name())
            .field("regions", &self.regions.len())
            .field("page_runs", &self.pages.run_count())
            .field("vad", &self.vad.len())
            .field("generation", &self.generation.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl GuestMemory {
    /// Direct-mapped fast translate: TLB[guest_page] → host ptr + offset, single
    /// bounds/tag check. Returns `None` on miss (caller falls back to region
    /// walk). Stays behind `RwLock` for interior mutability from `&self`.
    #[inline]
    #[must_use]
    #[allow(dead_code)]
    pub(crate) fn fast_translate(&self, va: u64, write: bool) -> Option<*mut u8> {
        let page_key = va >> 12;
        let current_generation = self.generation.load(Ordering::Acquire);
        let entry = self
            .fast_tlb
            .read()
            .ok()?
            .lookup(page_key, current_generation)?;
        if write && !entry.allow_w {
            return None;
        }
        if !write && !entry.allow_r {
            return None;
        }
        let page_offset = usize::try_from(va & 0xFFF).ok()?;
        // SAFETY: host is page base, offset < PAGE_SIZE.
        #[expect(unsafe_code)]
        Some(unsafe { entry.host.add(page_offset) })
    }

    /// Host page behind `va`, and whether the guest may write it.
    ///
    /// This is what a second address space needs to point its own page tables
    /// at these bytes (`crate::vm::Mirror`): the host address for stage 1 and
    /// the write bit for `AP[2]`. `None` when the page holds no host storage,
    /// which for the mirror means "leave it unmapped so the guest faults".
    ///
    /// Execute-only pages report `writable: false` rather than `None`: stage 1
    /// cannot express read-suppression, so the guest sees them as readable.
    #[must_use]
    pub(crate) fn page_host(&self, va: u64) -> Option<(usize, bool)> {
        let page_key = va >> 12;
        let host = self.backend.page_data_ptr_walk(page_key)?;
        let page_run = self.pages.lookup(page_key)?;
        // `PAGE_NOACCESS` has host memory and no right to it. Every other
        // protection lets x86 read, execute-only included.
        if page_run.state != PageState::Committed || page_run.protect.rwx() == 0 {
            return None;
        }
        let writable = page_run.protect.rwx() & crate::perm::WRITE as u8 != 0;
        Some((host as usize, writable))
    }

    /// The host mapping behind `va`.
    pub(crate) fn host_extent(&self, va: u64) -> Option<arena::HostExtent> {
        self.backend.host_extent(va)
    }

    /// Arenas released so far; it moves whenever a [`Self::host_extent`] dies.
    pub(crate) fn arenas_removed(&self) -> u64 {
        self.backend.arenas_removed()
    }

    /// See [`arena::ArenaSet::removed_since`].
    pub(crate) fn arenas_removed_since(&self, seen: u64) -> Option<impl Iterator<Item = u64> + '_> {
        self.backend.arenas_removed_since(seen)
    }

    /// Committed guest VA ranges inside `[va, end)`, page aligned.
    pub(crate) fn committed_ranges(&self, va: u64, end: u64) -> Vec<(u64, u64)> {
        self.pages
            .committed_ranges(va >> 12, end >> 12)
            .into_iter()
            .map(|(from, to)| (from << 12, to << 12))
            .collect()
    }

    /// How much memory the guest has committed, and how much of it is in RAM.
    #[must_use]
    pub fn usage(&self) -> MemoryUsage {
        let committed = self.committed_ranges(0, u64::MAX);
        MemoryUsage {
            committed: committed.iter().map(|(from, to)| to - from).sum(),
            resident: self.backend.resident_bytes(&committed),
        }
    }

    /// Create guest memory with the sole mmap-arena storage backend.
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            backend: MmapArenaBackend::new(),
            regions: RegionTable::new(),
            pages: PageMap::new(),
            vad: VadTable::new(),
            space_id: NEXT_SPACE_ID.fetch_add(1, Ordering::Relaxed),
            generation: AtomicU64::new(0),
            fast_tlb: RwLock::new(FastTlb::new()),
        }
    }

    /// Identity of this address space, unique for the life of the process.
    ///
    /// Stable for the instance and never reused, unlike its address. Together
    /// with [`Self::generation`] it identifies the guest code a decode was
    /// taken from, which is what a cache keyed by guest VA has to compare.
    #[must_use]
    pub(crate) fn space_id(&self) -> u64 {
        self.space_id
    }

    pub(crate) fn backend_name(&self) -> &'static str {
        self.backend.name()
    }

    /// Monotonic generation for TLB / pin invalidation.
    ///
    /// Bumped on map / protect / commit / decommit / release. The fast TLB
    /// stores this value at install time and misses when it diverges.
    /// Acquire load pairs with release bumps so concurrent threads see a
    /// consistent metadata epoch (even while guest execute is still process-locked).
    #[must_use]
    pub(crate) fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Bump the memory generation (release store for visibility).
    #[inline]
    fn bump_generation(&self) {
        // Saturating add without wrapping forever in pathological cases.
        let _ = self
            .generation
            .try_update(Ordering::AcqRel, Ordering::Acquire, |g| {
                Some(g.saturating_add(1))
            });
        // The slots of the fast TLB stay: each names the generation it is from,
        // and a lookup compares it before it uses the host pointer. Clearing all
        // of them wrote 160 KB per `VirtualAlloc`.
    }

    /// Full VAD allocation span when `addr` is an allocation base (`MEM_RELEASE`).
    #[must_use]
    pub(crate) fn allocation_span_at_base(&self, addr: u64) -> Option<(u64, usize)> {
        let node = self.vad.find_base(addr)?;
        let size = usize::try_from(node.size).ok()?;
        Some((node.allocation_base, size))
    }

    /// Software page map (tests / VirtualQuery plumbing).
    #[must_use]
    #[cfg_attr(not(test), expect(dead_code))]
    pub(crate) fn page_map(&self) -> &PageMap {
        &self.pages
    }
}

/// Fast-TLB install result: host page base + software permission snapshot.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PageTlbEntry {
    /// Non-owning host pointer to the guest page base.
    pub host: *mut u8,
    /// Software read permission at install time.
    pub allow_r: bool,
    /// Fast-store **capability** at install time, not the page's permission.
    ///
    /// `false` on an executable page even when it is `PAGE_EXECUTE_READWRITE`:
    /// a raw host store there must go through [`GuestMemory::write`] instead so
    /// code invalidation runs, and that slow path honours the protection and
    /// succeeds. See `mem::protect` module docs.
    pub allow_w: bool,
    /// [`GuestMemory::generation`] at install time.
    pub generation: u64,
}

#[derive(Clone, Copy)]
struct PageProtectMeta {
    allow_r: bool,
    allow_w: bool,
}
