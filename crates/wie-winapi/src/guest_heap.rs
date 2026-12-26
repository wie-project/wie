//! Guest process-heap: lock-free segregated free lists + an atomic bump cursor.
//!
//! ## Why there is no lock
//!
//! The heap's metadata lives in guest memory so that the in-guest `HeapAlloc`/
//! `HeapFree` stubs (`wie_runtime::guest_heap_accel`) and the host handlers
//! (`kernel32::heap`) run one allocator rather than two that have to agree.
//! A single lock over that metadata serialises every guest thread and every host
//! handler against each other — ~30 threads on a Chromium process — and a host
//! side that cannot take the lock has to refuse the allocation, which turns
//! contention into out-of-memory. So each piece of mutable state is updated by
//! a compare-and-swap instead:
//!
//! - **The bump cursor** ([`HEAP_CTRL_BUMP_OFFSET`]) is advanced by a CAS loop
//!   on both sides, so a limit check and the reservation that follows it are one
//!   indivisible step: no allocator can hand out bytes past the arena end, and
//!   none can hand out the same bytes twice.
//! - **Each size-class head** ([`HEAP_CTRL_HEAD_BASE`], stride 16) is a
//!   `{ head, tag }` pair swapped with a 16-byte compare-and-swap — `lock
//!   cmpxchg16b` in the stub, [`CpuEngine::mem_atomic_cas_u128`] on the host.
//!   Because the pointer and its tag move as a unit, a stale reader can never
//!   observe a half-updated cell, and the tag (bumped by every successful push
//!   or pop) breaks the ABA case where a block is popped and pushed back while a
//!   third thread still holds the pre-pop pair: that thread's CAS fails and it
//!   retries instead of splicing a live block into a list.
//!
//! Guest threads additionally cache blocks in a per-thread block reached through
//! their TEB (`TEB_HEAP_TCACHE_OFFSET`), so the hot `HeapAlloc`/`HeapFree` path
//! in guest code touches no atomics at all. Those caches belong to the stubs;
//! the host never allocates from or frees into one, and the only host code that
//! touches a cache is [`GuestHeap::flush_thread_cache`], which runs while the
//! owning thread is stopped at its exit.
//!
//! ## What is host-side only
//!
//! Large blocks (> [`LARGE_THRESHOLD`]) and the [`Self::live`] map never leave
//! the host: the stubs hand those requests back to the host handlers, which
//! best-fit from [`Self::large_free`] or the guest bump cursor. `live` is
//! bookkeeping for blocks a host handler allocated or a guest freed through one,
//! so a block that travels through a cache or a free list is in exactly one
//! place at a time: on a list, or in `live`, never both.

use std::collections::BTreeMap;

use foldhash::HashMap;
use foldhash::HashMapExt;
use wie_cpu::guest_layout::{
    HEAP_ARENA_WINDOW_BASE, HEAP_ARENA_WINDOW_SIZE, HEAP_BLOCK_HEADER_SIZE,
    HEAP_CREATE_ENABLE_EXECUTE, HEAP_CREATE_FLAGS, HEAP_CTL_BLOCK_COUNT, HEAP_CTL_BLOCK_SIZE,
    HEAP_CTL_FLAGS_OFFSET, HEAP_CTL_LIMIT_OFFSET, HEAP_CTL_LO_OFFSET, HEAP_CTL_MAGIC,
    HEAP_CTL_MAGIC_OFFSET, HEAP_CTL_MAX_OFFSET, HEAP_CTL_SEQ_OFFSET, HEAP_CTL_WINDOW_BASE,
    HEAP_CTL_WINDOW_END_OFFSET, HEAP_CTL_WINDOW_SIZE, HEAP_CTRL_BUMP_OFFSET, HEAP_CTRL_HEAD_BASE,
    HEAP_CTRL_HEAD_STRIDE, HEAP_FIXED_MAX_BLOCK, HEAP_FIXED_WINDOW_MIN, HEAP_GROWABLE_WINDOW,
    HEAP_PAYLOAD_ALIGN, HEAP_SEGMENT_GROW, HEAP_TCACHE_COUNT_OFFSET, HEAP_TCACHE_ENTRY_STRIDE,
    HEAP_TCACHE_HEAD_OFFSET, HEAP_TCACHE_TAIL_OFFSET,
};

use crate::guest_memory::{read_u64, write_u64};

/// Size-class ladder + large threshold, shared by every consumer of the guest
/// heap layout. Single home: [`wie_cpu::guest_layout`].
pub use wie_cpu::guest_layout::{HEAP_SIZE_CLASS_COUNT, LARGE_THRESHOLD, SIZE_CLASSES};

/// Attempts a host pop may make before it gives up and falls through to the
/// bump cursor.
///
/// Abandoning a pop is safe — nothing has been taken from the list, so the
/// caller simply allocates virgin space — which is what turns a pathological
/// storm on one class into a slower allocation instead of a host thread that
/// never returns. A push has no such escape (dropping it would strand the
/// block), so its loop only ever yields.
const HEAP_POP_CAS_ATTEMPTS: u32 = 4096;

/// Turns between yields once a compare-and-swap loop keeps losing.
const HEAP_CAS_YIELD_INTERVAL: u32 = 64;

/// Free large blocks: payload address → size.
///
/// Neighbours are merged, so a program that grows one buffer in small steps
/// reuses the space it leaves behind instead of walking through the arena.
#[derive(Debug, Clone, Default)]
struct LargeFree(BTreeMap<u64, u64>);

impl LargeFree {
    /// From one block's last byte to the payload of the block after it, whose
    /// size header sits in between.
    const GAP: u64 = HEAP_PAYLOAD_ALIGN;

    /// Give a block back, merged with the free blocks on either side.
    fn put(&mut self, mut address: u64, mut size: u64) {
        let next = address.saturating_add(size).saturating_add(Self::GAP);
        if let Some(next_size) = self.0.remove(&next) {
            size = size.saturating_add(Self::GAP).saturating_add(next_size);
        }
        if let Some((&before, &before_size)) = self.0.range(..address).next_back()
            && before.saturating_add(before_size).saturating_add(Self::GAP) == address
        {
            size = size.saturating_add(Self::GAP).saturating_add(before_size);
            address = before;
        }
        self.0.insert(address, size);
    }

    /// Keep what is left of a free run past its first `used` bytes.
    fn put_rest(&mut self, address: u64, size: u64, used: u64) {
        let taken = used.saturating_add(Self::GAP);
        if size > taken {
            self.0
                .insert(address.saturating_add(taken), size.saturating_sub(taken));
        }
    }

    /// Take `need` bytes from the smallest block that holds them.
    fn take(&mut self, need: u64) -> Option<u64> {
        let (&address, &size) = self
            .0
            .iter()
            .filter(|(_, size)| **size >= need)
            .min_by_key(|(_, size)| **size)?;
        self.0.remove(&address);
        self.put_rest(address, size, need);
        Some(address)
    }

    /// Grow the live block at `address` over the free block right after it.
    fn extend(&mut self, address: u64, old_size: u64, need: u64) -> bool {
        let next = address.saturating_add(old_size).saturating_add(Self::GAP);
        let Some(&next_size) = self.0.get(&next) else {
            return false;
        };
        let joined = old_size.saturating_add(Self::GAP).saturating_add(next_size);
        if joined < need {
            return false;
        }
        self.0.remove(&next);
        self.put_rest(address, joined, need);
        true
    }
}

/// Host-side model of the guest process heap region.
#[derive(Debug, Clone)]
pub struct GuestHeap {
    /// Inclusive base of the mapped heap region.
    pub base: u64,
    /// Exclusive end of the mapped heap region.
    pub end: u64,
    /// Host mirror of the bump cursor (always ≥ `base`, ≤ `end`).
    ///
    /// Not the authority while a guest control block is attached — the cursor in
    /// guest memory is, because the guest stubs advance it too. Kept for the
    /// host-only allocator and for `GDI` handle serials that want a
    /// high-water mark ([`Self::bump_cursor`]).
    bump: u64,
    /// Free lists used only when no guest control block is attached (a host-only
    /// heap: tests, and any session that never planted one).
    free_lists: [Vec<u64>; HEAP_SIZE_CLASS_COUNT],
    /// Free large blocks (size > [`LARGE_THRESHOLD`]).
    large_free: LargeFree,
    /// Live allocations: payload address → allocated size (class or large rounded).
    live: HashMap<u64, u64>,
    /// When set, the freelist heads, their tags and the bump cursor live in guest
    /// memory at this VA (shared with the in-guest `HeapAlloc`/`HeapFree`
    /// helpers).
    guest_ctrl_va: Option<u64>,
    /// The `HeapCreate` heaps this process owns, and their host-only state.
    created: CreatedHeaps,
}

impl GuestHeap {
    /// Creates an empty heap covering `[base, end)`.
    #[must_use]
    pub fn new(base: u64, end: u64) -> Self {
        Self {
            base,
            end,
            bump: base,
            free_lists: std::array::from_fn(|_| Vec::with_capacity(64)),
            large_free: LargeFree::default(),
            live: HashMap::with_capacity(4096),
            guest_ctrl_va: None,
            created: CreatedHeaps::default(),
        }
    }

    /// Attach the shared guest control block (bump cursor + freelist heads).
    pub fn attach_guest_control(&mut self, ctrl_va: u64) {
        self.guest_ctrl_va = Some(ctrl_va);
    }

    /// Guest VA of the shared control block, when one is attached.
    #[must_use]
    pub fn guest_control(&self) -> Option<u64> {
        self.guest_ctrl_va
    }

    /// The shared allocator core of this heap, when a guest control block is
    /// attached.
    fn core(&self, ctrl: u64) -> HeapCore {
        HeapCore::new(ctrl, self.base, self.end)
    }

    /// Read a `{ head, tag }` cell; `None` when the cell is not readable.
    ///
    /// Test-facing only: the allocator itself reads cells through
    /// [`HeapCore`], which this forwards to.
    #[cfg(test)]
    fn read_cell(engine: &mut dyn wie_cpu::CpuEngine, cell: u64) -> Option<(u64, u64)> {
        HeapCore::read_cell(engine, cell)
    }

    /// Swap `{ head, tag }` for `{ new_head, tag + 1 }` on `cell`.
    ///
    /// Test-facing only, like [`Self::read_cell`].
    #[cfg(test)]
    fn cas_cell(
        engine: &mut dyn wie_cpu::CpuEngine,
        cell: u64,
        expected: (u64, u64),
        new_head: u64,
    ) -> Result<bool, wie_cpu::CpuError> {
        HeapCore::cas_cell(engine, cell, expected, new_head)
    }

    /// Pull the free-list head for `class` off its `{ head, tag }` cell.
    fn pop_shared(
        &mut self,
        engine: &mut dyn wie_cpu::CpuEngine,
        ctrl: u64,
        class: usize,
    ) -> Option<u64> {
        self.core(ctrl).pop(engine, class)
    }

    /// Push the chain `[chain_head … chain_tail]` onto `class`'s free list.
    fn push_chain(
        &mut self,
        engine: &mut dyn wie_cpu::CpuEngine,
        ctrl: u64,
        class: usize,
        chain_head: u64,
        chain_tail: u64,
    ) -> bool {
        self.core(ctrl)
            .push_chain(engine, class, chain_head, chain_tail)
    }

    /// Reserve `rounded` bytes of virgin space, advancing the guest bump cursor.
    fn bump_alloc_shared(
        &mut self,
        engine: &mut dyn wie_cpu::CpuEngine,
        ctrl: u64,
        rounded: u64,
    ) -> Option<u64> {
        let block = self.core(ctrl).bump(engine, rounded)?;
        self.bump = block.saturating_add(rounded);
        Some(block)
    }

    /// Write the size header a block carries at `payload - 8`.
    fn publish_block(&self, engine: &mut dyn wie_cpu::CpuEngine, address: u64, rounded: u64) {
        HeapCore::publish(engine, address, rounded);
    }

    /// Read the bump cursor from guest memory into the host mirror (O(1)).
    ///
    /// Only for [`Self::bump_cursor`] consumers (`GDI` handle serials): the host
    /// never writes the cursor back, because the annex is the guest's to advance
    /// and a stale mirror written over it would hand out live bytes again.
    pub fn sync_bump_from_guest(&mut self, engine: &mut dyn wie_cpu::CpuEngine) {
        let Some(ctrl) = self.guest_ctrl_va else {
            return;
        };
        if let Ok(bump) = read_u64(engine, ctrl.wrapping_add(HEAP_CTRL_BUMP_OFFSET)) {
            self.bump = bump;
        }
    }

    /// High-water mark of the bump cursor (not a free cursor).
    #[must_use]
    pub fn bump_cursor(&self) -> u64 {
        self.bump
    }

    /// Number of live allocations (debug / handle serial helpers).
    #[must_use]
    pub fn live_count(&self) -> usize {
        self.live.len()
    }

    /// Allocates `size` bytes (16-byte aligned) without an engine, from the
    /// host-only allocator. Returns 0 on OOM.
    ///
    /// A heap with a guest control block attached must use
    /// [`Self::alloc_coherent`]: this path's free lists are not the guest's.
    #[inline]
    pub fn alloc(&mut self, size: u64) -> u64 {
        self.alloc_virgin(size).0
    }

    /// Like [`Self::alloc`], and also reports whether the block came straight
    /// from the bump cursor.
    ///
    /// Bump space was never handed out before, and the heap arena is mapped
    /// demand-zero, so such a block is already zero: a caller that must return
    /// zeroed memory can skip the memset instead of materialising pages the
    /// guest may never read.
    #[inline]
    pub fn alloc_virgin(&mut self, size: u64) -> (u64, bool) {
        if size == 0 {
            return (0, false);
        }
        let rounded = round_up_size(size);
        if rounded == 0 {
            return (0, false);
        }

        if rounded <= LARGE_THRESHOLD {
            let class = size_class_index(rounded);
            if let Some(addr) = self.free_lists.get_mut(class).and_then(std::vec::Vec::pop) {
                self.live.insert(addr, rounded);
                return (addr, false);
            }
            (self.bump_alloc(rounded), true)
        } else {
            if let Some(addr) = self.take_large(rounded) {
                return (addr, false);
            }
            (self.bump_alloc(rounded), true)
        }
    }

    /// Allocates through the shared guest allocator when a control block is
    /// attached, else from the host-only one. Returns 0 on OOM.
    pub fn alloc_coherent(&mut self, engine: &mut dyn wie_cpu::CpuEngine, size: u64) -> u64 {
        self.alloc_coherent_virgin(engine, size).0
    }

    /// Like [`Self::alloc_coherent`], and also reports whether the block came
    /// from virgin bump space — see [`Self::alloc_virgin`].
    ///
    /// Class-sized requests pop the shared free list (one `cmpxchg16b`) and fall
    /// through to the bump cursor when it is empty; large requests best-fit the
    /// host's large list first. Neither can refuse an allocation: a CAS that
    /// keeps losing is abandoned in favour of virgin space, which the atomic
    /// cursor is what makes safe.
    pub fn alloc_coherent_virgin(
        &mut self,
        engine: &mut dyn wie_cpu::CpuEngine,
        size: u64,
    ) -> (u64, bool) {
        let Some(ctrl) = self.guest_ctrl_va else {
            return self.alloc_virgin(size);
        };
        if size == 0 {
            return (0, false);
        }
        let rounded = round_up_size(size);
        if rounded == 0 {
            return (0, false);
        }

        if rounded > LARGE_THRESHOLD {
            if let Some(addr) = self.take_large(rounded) {
                self.publish_block(
                    engine,
                    addr,
                    self.live.get(&addr).copied().unwrap_or(rounded),
                );
                return (addr, false);
            }
        } else {
            let class = size_class_index(rounded);
            if let Some(addr) = self.pop_shared(engine, ctrl, class) {
                self.publish_block(engine, addr, rounded);
                self.live.insert(addr, rounded);
                return (addr, false);
            }
        }

        let Some(addr) = self.bump_alloc_shared(engine, ctrl, rounded) else {
            return (0, false);
        };
        self.publish_block(engine, addr, rounded);
        self.live.insert(addr, rounded);
        (addr, true)
    }

    /// Best-fit a large block out of the host's large free list.
    fn take_large(&mut self, rounded: u64) -> Option<u64> {
        let address = self.large_free.take(rounded)?;
        self.live.insert(address, rounded);
        Some(address)
    }

    /// Frees a previously allocated block. Returns `true` if the address was live.
    #[inline]
    pub fn free(&mut self, address: u64) -> bool {
        if address == 0 {
            return false;
        }
        let Some(size) = self.live.remove(&address) else {
            return false;
        };
        if size <= LARGE_THRESHOLD {
            let class = size_class_index(size);
            if let Some(list) = self.free_lists.get_mut(class) {
                list.push(address);
            }
        } else {
            self.large_free.put(address, size);
        }
        true
    }

    /// Free that also accepts guest-allocated blocks (size from the header).
    pub fn free_coherent(&mut self, engine: &mut dyn wie_cpu::CpuEngine, address: u64) -> bool {
        if address == 0 {
            return true;
        }
        let Some(ctrl) = self.guest_ctrl_va else {
            return self.free(address);
        };

        if let Some(size) = self.live.remove(&address) {
            return self.free_known_block(engine, ctrl, address, size);
        }

        // Guest-side alloc (or host lost the live entry): size header is the source of truth.
        // Zeroed header after a prior free → double-free / unknown → false.
        if address >= self.base
            && address < self.end
            && let Some(size) = read_u64(engine, address.wrapping_sub(HEAP_BLOCK_HEADER_SIZE)).ok()
            && size != 0
        {
            return self.free_known_block(engine, ctrl, address, size);
        }
        false
    }

    /// Push a block onto its size class's shared free list, or onto the host's
    /// large list.
    ///
    /// A single block is a one-element chain, which is the same push a flushed
    /// thread cache performs — so the stubs, the host frees and the host's
    /// exit-time flush all splice blocks the same way.
    fn free_known_block(
        &mut self,
        engine: &mut dyn wie_cpu::CpuEngine,
        ctrl: u64,
        address: u64,
        size: u64,
    ) -> bool {
        if size == 0 {
            return false;
        }
        // A zeroed size header is this block's freed marker: `free_coherent`
        // reads it for a block the host never allocated, so a second free of the
        // same pointer is rejected instead of pushed twice. Written *before* the
        // block becomes reachable from a shared list — a pop that allocates it
        // in between would otherwise have its header wiped under it, and the
        // block's next free would read as the double free it is not.
        self.publish_block(engine, address, 0);
        if size > LARGE_THRESHOLD {
            self.large_free.put(address, size);
        } else {
            let class = size_class_index(size);
            if !self.push_chain(engine, ctrl, class, address, address) {
                // The cell is not writable at all: keep the block live so the
                // caller sees the failure instead of losing it.
                tracing::warn!("guest heap free-list cell unavailable: HeapFree failed");
                return false;
            }
        }
        true
    }

    /// Flush a thread's per-thread cache back to the shared free lists.
    ///
    /// Called while the owning thread is stopped (its exit), which is the only
    /// moment the host may touch another thread's cache. Each class is one
    /// `cmpxchg16b` push of the whole cached chain, and the entry is cleared so
    /// a recycled cache block starts empty. Returns the number of blocks
    /// returned to the shared lists.
    pub fn flush_thread_cache(
        &mut self,
        engine: &mut dyn wie_cpu::CpuEngine,
        cache_va: u64,
    ) -> usize {
        let Some(ctrl) = self.guest_ctrl_va else {
            return 0;
        };
        if cache_va == 0 {
            return 0;
        }
        let mut flushed = 0_usize;
        for class in 0..HEAP_SIZE_CLASS_COUNT {
            let Some(class_u64) = u64::try_from(class).ok() else {
                break;
            };
            let Some(entry) = class_u64
                .checked_mul(HEAP_TCACHE_ENTRY_STRIDE)
                .and_then(|offset| cache_va.checked_add(offset))
            else {
                break;
            };
            let head = read_u64(engine, entry.wrapping_add(HEAP_TCACHE_HEAD_OFFSET)).unwrap_or(0);
            if head == 0 {
                continue;
            }
            let tail =
                read_u64(engine, entry.wrapping_add(HEAP_TCACHE_TAIL_OFFSET)).unwrap_or(head);
            let count = read_u64(engine, entry.wrapping_add(HEAP_TCACHE_COUNT_OFFSET)).unwrap_or(0);
            if !self.push_chain(engine, ctrl, class, head, tail) {
                tracing::warn!(class, "thread heap cache could not be flushed");
                continue;
            }
            let mut empty = [0_u8; HEAP_TCACHE_COUNT_OFFSET as usize + 8];
            drop(engine.mem_write(entry, &mut empty));
            flushed = flushed.saturating_add(usize::try_from(count).unwrap_or(0));
        }
        flushed
    }

    /// Returns the allocated size of a live block (HeapSize semantics: block size).
    #[inline]
    pub fn size_of(&self, address: u64) -> Option<u64> {
        self.live.get(&address).copied()
    }

    /// Whether `address` is a currently live allocation.
    #[inline]
    pub fn is_live(&self, address: u64) -> bool {
        self.live.contains_key(&address)
    }

    /// Tries to satisfy realloc without moving the block.
    ///
    /// Returns `Some(address)` if the existing physical block is large enough;
    /// `None` if the caller must allocate a new block and copy.
    #[inline]
    pub fn try_realloc_in_place(&mut self, address: u64, new_size: u64) -> Option<u64> {
        let old_size = self.live.get(&address).copied()?;
        let rounded_new = round_up_size(new_size);
        if rounded_new == 0 {
            return None;
        }
        // Physical size stays `old_size` so freelist class remains correct on free.
        if rounded_new <= old_size {
            return Some(address);
        }
        None
    }

    /// Block size for `ptr`: host live-table first, else the guest-side header
    /// (the `u64` length each allocator stores immediately before the payload).
    ///
    /// Shared fallback for `HeapReAlloc`, CRT `realloc`, and `HeapSize` — all
    /// must size a block the host live table has no entry for, so the guest
    /// header is the only source of truth.
    pub fn size_from_header(
        &self,
        engine: &mut dyn wie_cpu::CpuEngine,
        block_va: u64,
    ) -> Option<u64> {
        if let Some(size) = self.live.get(&block_va) {
            return Some(*size);
        }
        // Below the header there is no room for a length field at all.
        if block_va < HEAP_BLOCK_HEADER_SIZE {
            return None;
        }
        read_u64(engine, block_va.wrapping_sub(HEAP_BLOCK_HEADER_SIZE)).ok()
    }

    /// Realloc shared by `HeapReAlloc` and CRT `realloc`: try in-place first;
    /// on the move path allocate a fresh block, copy `min(old, new)` bytes
    /// (`memmove` semantics via bulk guest copy), and free the original.
    ///
    /// Returns `(address, old_size)`. `address == 0` means the new allocation
    /// failed — per Microsoft Learn the original block stays live. Zero-fill
    /// of a grown tail is the caller's policy (`HEAP_ZERO_MEMORY`), not ours.
    pub fn realloc_coherent(
        &mut self,
        engine: &mut dyn wie_cpu::CpuEngine,
        block_va: u64,
        new_size: u64,
    ) -> anyhow::Result<(u64, u64)> {
        if let Some(same) = self.try_realloc_in_place(block_va, new_size) {
            let old_size = self.size_of(block_va).unwrap_or(new_size);
            return Ok((same, old_size));
        }
        let old_size = self.size_from_header(engine, block_va).unwrap_or(0);
        if let Some(ctrl) = self.guest_ctrl_va
            && old_size > LARGE_THRESHOLD
        {
            let rounded = round_up_size(new_size);
            if self.large_free.extend(block_va, old_size, rounded)
                || self.core(ctrl).extend(engine, block_va, old_size, rounded)
            {
                self.publish_block(engine, block_va, rounded);
                self.live.insert(block_va, rounded);
                return Ok((block_va, old_size));
            }
        }
        let new_addr = self.alloc_coherent(engine, new_size);
        if new_addr == 0 {
            return Ok((0, old_size));
        }
        let copy_len = usize::try_from(old_size.min(new_size)).unwrap_or(0);
        if copy_len > 0 && !engine.mem_copy(new_addr, block_va, copy_len) {
            // Bounce buffer when the engine cannot bulk-copy.
            let mut bytes = vec![0_u8; copy_len];
            engine.mem_read(block_va, &mut bytes)?;
            engine.mem_write(new_addr, &bytes)?;
        }
        let _ = self.free_coherent(engine, block_va);
        Ok((new_addr, old_size))
    }

    fn bump_alloc(&mut self, rounded: u64) -> u64 {
        // Layout matches guest helper: size header, then aligned payload.
        // payload = align16(bump + header); header at payload-header; bump' = payload + rounded.
        let Some(pre) = self.bump.checked_add(HEAP_BLOCK_HEADER_SIZE) else {
            return 0;
        };
        let payload = pre.wrapping_add(HEAP_PAYLOAD_ALIGN - 1) & !(HEAP_PAYLOAD_ALIGN - 1);
        if payload < self.base {
            return 0;
        }
        let Some(end) = payload.checked_add(rounded) else {
            return 0;
        };
        if end > self.end || end < payload {
            return 0;
        }
        self.bump = end;
        self.live.insert(payload, rounded);
        payload
    }
}

// ── `HeapCreate` heaps ────────────────────────────────────────────────

/// Guest page mask used to round arena sizes up to whole pages.
const PAGE_MASK: u64 = 0x1000 - 1;

/// `size` rounded up to a 4 KiB guest page.
fn round_up_page(size: u64) -> u64 {
    size.saturating_add(PAGE_MASK) & !PAGE_MASK
}

/// Why `HeapCreate` refused to make a heap.
///
/// Windows' two documented failures, each of which the caller reports with its
/// own `GetLastError`: a malformed request, and a request the process cannot
/// back with memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeapCreateError {
    /// Unknown `flOptions` bits, or `dwMaximumSize` below `dwInitialSize`.
    InvalidParameter,
    /// No control block left in the heap-control window, or no guest address
    /// space for the arena.
    OutOfMemory,
}

/// Host-side view of one live `HeapCreate` heap, read back from its control
/// block in guest memory.
///
/// The control block is the authority, not this snapshot: it is what the
/// in-guest stubs mutate, and re-reading a field costs one guest load. A
/// snapshot is taken at the start of a host operation so the operation is
/// consistent with what the guest saw.
#[derive(Debug, Clone, Copy)]
pub struct CreatedHeapInfo {
    /// The handle: the guest VA of the control block.
    pub handle: u64,
    /// Creation flags (`HEAP_NO_SERIALIZE` …, plus `HEAP_ZERO_MEMORY` as the
    /// heap's default for every allocation).
    pub flags: u64,
    /// Arena reservation base, and the lowest address a block can have.
    pub lo: u64,
    /// End of the committed part of the arena — the stubs' upper block bound
    /// and the bump limit.
    pub limit: u64,
    /// End of the arena reservation (the growth ceiling).
    pub window_end: u64,
    /// `dwMaximumSize`; `0` for a growable heap.
    pub max_size: u64,
}

impl CreatedHeapInfo {
    /// The allocator core this heap runs on.
    #[must_use]
    pub fn core(&self) -> HeapCore {
        HeapCore::new(self.handle, self.lo, self.limit)
    }

    /// Whether the heap may commit past its first segment.
    #[must_use]
    pub fn growable(&self) -> bool {
        self.max_size == 0
    }

    /// Largest block this heap will hand out.
    ///
    /// Windows' `0x7FFF8` cap applies to fixed-size heaps only; a growable heap
    /// is bounded by its arena instead.
    #[must_use]
    pub fn max_block(&self) -> u64 {
        if self.growable() {
            self.window_end.saturating_sub(self.lo)
        } else {
            HEAP_FIXED_MAX_BLOCK
        }
    }
}

/// The created-heap registry: which control blocks are handed out, in which
/// order, and the host-only state that belongs to them.
///
/// Deliberately small. Everything an allocation needs is in the heap's control
/// block, because the stubs reach it without a lock; this side only has to
/// answer questions the guest cannot ask itself (`GetProcessHeaps`) and hold
/// the large-block lists, whose callers all arrive on the host.
#[derive(Debug, Clone, Default)]
pub struct CreatedHeaps {
    /// Control blocks handed out from the window so far.
    next_block: usize,
    /// Live handles, in creation order.
    handles: Vec<u64>,
    /// Next creation sequence number.
    next_seq: u64,
    /// Whether the control-block window has been mapped into guest memory.
    window_mapped: bool,
    /// Whether the arena window has been reserved from the guest's
    /// `VirtualAlloc` address space.
    arena_reserved: bool,
    /// Free VA runs inside [`HEAP_ARENA_WINDOW_BASE`], in address order.
    ///
    /// First-fit with coalescing, the same shape the worker-stack allocator
    /// uses: a heap takes one run for its whole arena and gives it back on
    /// `HeapDestroy`, so a process that creates and destroys heaps does not
    /// leak address space.
    arena_free: Vec<(u64, u64)>,
    /// Large (`> LARGE_THRESHOLD`) free blocks, per heap handle.
    large_free: HashMap<u64, LargeFree>,
}

impl CreatedHeaps {
    /// Live handles, in creation order.
    #[must_use]
    pub fn handles(&self) -> &[u64] {
        &self.handles
    }

    /// Whether the control-block window is already mapped.
    #[must_use]
    pub fn window_mapped(&self) -> bool {
        self.window_mapped
    }

    /// Record that the window is mapped.
    pub fn set_window_mapped(&mut self) {
        self.window_mapped = true;
    }

    /// Take a run of `len` bytes out of the arena window, first fit.
    fn take_arena(&mut self, len: u64) -> Option<u64> {
        let index = self
            .arena_free
            .iter()
            .position(|(_, run_len)| *run_len >= len)?;
        let (base, run_len) = *self.arena_free.get(index)?;
        if run_len == len {
            let _ = self.arena_free.remove(index);
        } else if let Some(run) = self.arena_free.get_mut(index) {
            run.0 = base.saturating_add(len);
            run.1 = run_len.saturating_sub(len);
        }
        Some(base)
    }

    /// Give a run back, coalescing with its neighbours.
    fn return_arena(&mut self, base: u64, len: u64) {
        if len == 0 {
            return;
        }
        let index = self
            .arena_free
            .iter()
            .position(|(run_base, _)| *run_base > base)
            .unwrap_or(self.arena_free.len());
        self.arena_free.insert(index, (base, len));
        // Coalesce with the following run, then with the preceding one: each
        // step only ever grows a neighbouring entry, so a freed arena merges
        // back into one run and the window cannot fragment.
        let next = self.arena_free.get(index + 1).copied();
        if let Some((next_base, next_len)) = next
            && next_base == base.saturating_add(len)
            && let Some(run) = self.arena_free.get_mut(index)
        {
            run.1 = run.1.saturating_add(next_len);
            let _ = self.arena_free.remove(index + 1);
        }
        let merged_len = self.arena_free.get(index).map_or(len, |(_, l)| *l);
        let previous = match index.checked_sub(1) {
            Some(previous) => self.arena_free.get(previous).copied(),
            None => None,
        };
        if let Some((previous_base, previous_len)) = previous
            && previous_base.saturating_add(previous_len) == base
            && index > 0
        {
            if let Some(run) = self.arena_free.get_mut(index - 1) {
                run.1 = run.1.saturating_add(merged_len);
            }
            let _ = self.arena_free.remove(index);
        }
    }
}

impl GuestHeap {
    /// The created-heap registry.
    #[must_use]
    pub fn created(&self) -> &CreatedHeaps {
        &self.created
    }

    /// Read a created heap's control block back, or `None` when `handle` is not
    /// a live one.
    ///
    /// The check is the stubs': the value has to lie inside the control-block
    /// window (so no dereference can leave mapped memory) and carry the magic.
    /// `HeapDestroy` clears the magic first, so a destroyed handle answers
    /// `None` from then on even while its page is still readable.
    pub fn created_heap_info(
        engine: &mut dyn wie_cpu::CpuEngine,
        handle: u64,
    ) -> Option<CreatedHeapInfo> {
        if handle < HEAP_CTL_WINDOW_BASE || handle >= HEAP_CTL_WINDOW_BASE + HEAP_CTL_WINDOW_SIZE {
            return None;
        }
        let magic = read_u64(engine, handle.checked_add(HEAP_CTL_MAGIC_OFFSET)?).ok()?;
        if magic != HEAP_CTL_MAGIC {
            return None;
        }
        Some(CreatedHeapInfo {
            handle,
            flags: read_u64(engine, handle + HEAP_CTL_FLAGS_OFFSET).ok()?,
            lo: read_u64(engine, handle + HEAP_CTL_LO_OFFSET).ok()?,
            limit: read_u64(engine, handle + HEAP_CTL_LIMIT_OFFSET).ok()?,
            window_end: read_u64(engine, handle + HEAP_CTL_WINDOW_END_OFFSET).ok()?,
            max_size: read_u64(engine, handle + HEAP_CTL_MAX_OFFSET).ok()?,
        })
    }

    /// Whether `handle` names a live created heap.
    pub fn is_created_heap(engine: &mut dyn wie_cpu::CpuEngine, handle: u64) -> bool {
        Self::created_heap_info(engine, handle).is_some()
    }

    /// Reserve the arena window if nothing else has, and start the run list.
    ///
    /// Idempotent, and also the seam the session's install uses: it reserves the
    /// window before any guest code runs so the guest's own `VirtualAlloc` can
    /// never hand out address space a private heap is about to take. A window
    /// that is already reserved (by either caller) is accepted.
    pub fn reserve_arena_window(
        &mut self,
        engine: &mut dyn wie_cpu::CpuEngine,
    ) -> Result<(), HeapCreateError> {
        if self.created.arena_reserved {
            return Ok(());
        }
        let query = engine.virtual_query(HEAP_ARENA_WINDOW_BASE);
        let already = query.allocation_base == HEAP_ARENA_WINDOW_BASE
            && query.state & wie_cpu::MEM_RESERVE != 0;
        if !already {
            let size = usize::try_from(HEAP_ARENA_WINDOW_SIZE)
                .map_err(|_| HeapCreateError::OutOfMemory)?;
            engine
                .virtual_alloc(
                    HEAP_ARENA_WINDOW_BASE,
                    size,
                    wie_cpu::MEM_RESERVE,
                    wie_cpu::protect::PAGE_READWRITE,
                )
                .map_err(|_| HeapCreateError::OutOfMemory)?;
        }
        self.created.arena_free = vec![(HEAP_ARENA_WINDOW_BASE, HEAP_ARENA_WINDOW_SIZE)];
        self.created.arena_reserved = true;
        Ok(())
    }

    /// Map the control-block window if this is the first heap.
    ///
    /// Idempotent, and the reason a `HeapCreate` heap's handle is reachable
    /// from guest code at all: the page is mapped RW (the stubs and the guest
    /// never execute it) before any control block is planted.
    pub fn map_created_window(
        &mut self,
        engine: &mut dyn wie_cpu::CpuEngine,
    ) -> Result<(), HeapCreateError> {
        if self.created.window_mapped {
            return Ok(());
        }
        let size =
            usize::try_from(HEAP_CTL_WINDOW_SIZE).map_err(|_| HeapCreateError::OutOfMemory)?;
        engine
            .mem_map(HEAP_CTL_WINDOW_BASE, size, wie_cpu::RwxPerms::READ_WRITE)
            .map_err(|_| HeapCreateError::OutOfMemory)?;
        self.created.set_window_mapped();
        Ok(())
    }

    /// `HeapCreate`: a control block plus an arena reservation, returning the
    /// handle (the control block's guest VA).
    ///
    /// The arena is reserved in one contiguous window and committed in
    /// [`HEAP_SEGMENT_GROW`] chunks, so every block of the heap lies inside one
    /// `[lo, window_end)` range: that is what lets the in-guest stubs validate a
    /// free-list head with two compares instead of a segment walk.
    pub fn create_heap(
        &mut self,
        engine: &mut dyn wie_cpu::CpuEngine,
        flags: u64,
        initial_size: u64,
        max_size: u64,
    ) -> Result<u64, HeapCreateError> {
        if flags & !HEAP_CREATE_FLAGS != 0 {
            return Err(HeapCreateError::InvalidParameter);
        }
        if max_size != 0 && max_size < initial_size {
            return Err(HeapCreateError::InvalidParameter);
        }
        let index = self.created.next_block;
        if index >= HEAP_CTL_BLOCK_COUNT {
            return Err(HeapCreateError::OutOfMemory);
        }
        self.map_created_window(engine)?;
        let Some(block) = u64::try_from(index)
            .ok()
            .and_then(|index| index.checked_mul(HEAP_CTL_BLOCK_SIZE))
            .and_then(|offset| HEAP_CTL_WINDOW_BASE.checked_add(offset))
        else {
            return Err(HeapCreateError::OutOfMemory);
        };

        self.reserve_arena_window(engine)?;
        // A fixed heap takes exactly its maximum (Windows' own heap contract); a
        // growable one takes the cap and commits as it goes.
        let window = if max_size == 0 {
            HEAP_GROWABLE_WINDOW
        } else {
            round_up_page(max_size).max(HEAP_FIXED_WINDOW_MIN)
        };
        let protect = if flags & HEAP_CREATE_ENABLE_EXECUTE != 0 {
            wie_cpu::protect::PAGE_EXECUTE_READWRITE
        } else {
            wie_cpu::protect::PAGE_READWRITE
        };
        let Some(base) = self.created.take_arena(window) else {
            return Err(HeapCreateError::OutOfMemory);
        };
        // First segment: at least one growth chunk, at least the initial size,
        // never past the window itself.
        let initial = round_up_page(initial_size)
            .max(HEAP_SEGMENT_GROW.min(window))
            .min(window);
        let initial_usize = usize::try_from(initial).map_err(|_| HeapCreateError::OutOfMemory)?;
        if engine
            .virtual_alloc(base, initial_usize, wie_cpu::MEM_COMMIT, protect)
            .is_err()
        {
            self.created.return_arena(base, window);
            return Err(HeapCreateError::OutOfMemory);
        }

        // Plant the block: everything the stubs read, then the sequence number.
        let zeros = vec![0_u8; usize::try_from(HEAP_CTL_BLOCK_SIZE).unwrap_or(0x1000)];
        if engine.mem_write(block, &zeros).is_err() {
            drop(engine.virtual_free(base, initial_usize, wie_cpu::MEM_DECOMMIT));
            self.created.return_arena(base, window);
            return Err(HeapCreateError::OutOfMemory);
        }
        let seq = self.created.next_seq;
        let mut tail = [0_u8; 0x40];
        let fields: [(u64, u64); 7] = [
            (HEAP_CTL_LIMIT_OFFSET, base + initial),
            (HEAP_CTL_MAGIC_OFFSET, HEAP_CTL_MAGIC),
            (HEAP_CTL_FLAGS_OFFSET, flags),
            (HEAP_CTL_LO_OFFSET, base),
            (HEAP_CTL_WINDOW_END_OFFSET, base + window),
            (HEAP_CTL_MAX_OFFSET, max_size),
            (HEAP_CTL_SEQ_OFFSET, seq),
        ];
        for (offset, value) in fields {
            let at = match usize::try_from(offset.checked_sub(HEAP_CTL_LIMIT_OFFSET).unwrap_or(0)) {
                Ok(at) => at,
                Err(_) => continue,
            };
            if let Some(slot) = tail.get_mut(at..at + 8) {
                slot.copy_from_slice(&value.to_le_bytes());
            }
        }
        let wrote_block = engine
            .mem_write(block + HEAP_CTL_LIMIT_OFFSET, &tail)
            .is_ok()
            // The bump cursor starts at the arena base, exactly as the process
            // heap's does.
            && write_u64(engine, block + HEAP_CTRL_BUMP_OFFSET, base).is_ok();
        if !wrote_block {
            drop(engine.virtual_free(base, initial_usize, wie_cpu::MEM_DECOMMIT));
            self.created.return_arena(base, window);
            return Err(HeapCreateError::OutOfMemory);
        }

        self.created.next_block = index.saturating_add(1);
        self.created.next_seq = seq.saturating_add(1);
        self.created.handles.push(block);
        Ok(block)
    }

    /// Commit more of a created heap's arena, extending its bump limit by at
    /// least `needed` bytes while the window has them.
    ///
    /// Serialised by the caller's hold on the heap shard — every host path into
    /// the heap takes it, and the in-guest stubs never grow (they hand the
    /// request back instead). Returns the new limit, or `None` when the heap is
    /// fixed-size and full.
    fn grow_created_heap(
        &mut self,
        engine: &mut dyn wie_cpu::CpuEngine,
        info: &CreatedHeapInfo,
        needed: u64,
    ) -> Option<u64> {
        // Re-read rather than trusting the snapshot: another host thread may
        // have grown this heap between the snapshot and this call.
        let limit = read_u64(engine, info.handle + HEAP_CTL_LIMIT_OFFSET).ok()?;
        let end = read_u64(engine, info.handle + HEAP_CTL_WINDOW_END_OFFSET).ok()?;
        if limit >= end || info.max_size != 0 {
            return None;
        }
        let chunk = round_up_page(needed)
            .max(round_up_page(limit.saturating_sub(info.lo) / 8))
            .max(HEAP_SEGMENT_GROW)
            .min(end.saturating_sub(limit));
        let chunk_usize = usize::try_from(chunk).ok()?;
        let protect = if info.flags & HEAP_CREATE_ENABLE_EXECUTE != 0 {
            wie_cpu::protect::PAGE_EXECUTE_READWRITE
        } else {
            wie_cpu::protect::PAGE_READWRITE
        };
        if engine
            .virtual_alloc(limit, chunk_usize, wie_cpu::MEM_COMMIT, protect)
            .is_err()
        {
            return None;
        }
        let new_limit = limit.saturating_add(chunk);
        write_u64(engine, info.handle + HEAP_CTL_LIMIT_OFFSET, new_limit).ok()?;
        Some(new_limit)
    }

    /// `HeapAlloc` on a created heap: publish a class block, else virgin space,
    /// else grow once and retry.
    ///
    /// Returns `(block, virgin)`. `block == 0` is out of memory; `virgin` says
    /// the block came straight from the bump cursor, so it is already the zeros
    /// a `HEAP_ZERO_MEMORY` caller wants and need not be written again.
    pub fn created_heap_alloc(
        &mut self,
        engine: &mut dyn wie_cpu::CpuEngine,
        info: &CreatedHeapInfo,
        size: u64,
    ) -> (u64, bool) {
        // Re-read the block: growth moves the committed top, and a caller that
        // has been holding its snapshot since before it would size the arena
        // short and grow the heap again for nothing.
        let info = &Self::created_heap_info(engine, info.handle).unwrap_or(*info);
        let requested = size.max(1);
        if requested > info.max_block() {
            return (0, false);
        }
        let rounded = round_up_size(requested);
        if rounded == 0 {
            return (0, false);
        }
        if rounded > LARGE_THRESHOLD {
            if let Some(block) = self
                .created
                .large_free
                .get_mut(&info.handle)
                .and_then(|free| free.take(rounded))
            {
                HeapCore::publish(engine, block, rounded);
                return (block, false);
            }
        } else {
            let class = size_class_index(rounded);
            if let Some(block) = info.core().pop(engine, class) {
                HeapCore::publish(engine, block, rounded);
                return (block, false);
            }
        }
        if let Some(block) = info.core().bump(engine, rounded) {
            HeapCore::publish(engine, block, rounded);
            return (block, true);
        }
        // Out of committed space: grow once and retry the bump. The free lists
        // are unchanged by growth, so a second pop cannot succeed where the
        // first failed.
        let needed = rounded.saturating_add(HEAP_BLOCK_HEADER_SIZE + HEAP_PAYLOAD_ALIGN);
        if self.grow_created_heap(engine, info, needed).is_none() {
            return (0, false);
        }
        let grown = Self::created_heap_info(engine, info.handle).unwrap_or(*info);
        match grown.core().bump(engine, rounded) {
            Some(block) => {
                HeapCore::publish(engine, block, rounded);
                (block, true)
            }
            None => (0, false),
        }
    }

    /// `HeapFree` on a created heap: `false` when the block is not this heap's
    /// or is not a live block (a free into the wrong heap, or a double free).
    pub fn created_heap_free(
        &mut self,
        engine: &mut dyn wie_cpu::CpuEngine,
        info: &CreatedHeapInfo,
        block: u64,
    ) -> bool {
        if block == 0 {
            return true;
        }
        // Same reason as the allocator: a block in a segment committed after the
        // caller's snapshot was taken is still this heap's.
        let info = &Self::created_heap_info(engine, info.handle).unwrap_or(*info);
        if block < info.lo || block >= info.limit {
            return false;
        }
        let Some(size) = HeapCore::block_size(engine, block) else {
            return false;
        };
        if size > LARGE_THRESHOLD {
            self.created
                .large_free
                .entry(info.handle)
                .or_default()
                .put(block, size);
            HeapCore::publish(engine, block, 0);
            return true;
        }
        // Zero the header before the block becomes reachable from a shared
        // list, as the process heap does: the header is the double-free marker.
        HeapCore::publish(engine, block, 0);
        let class = size_class_index(size);
        if !info.core().push_chain(engine, class, block, block) {
            tracing::warn!("created heap free-list cell unavailable: HeapFree failed");
            return false;
        }
        true
    }

    /// `HeapSize` on a created heap: the block's own size header.
    pub fn created_heap_size(
        engine: &mut dyn wie_cpu::CpuEngine,
        info: &CreatedHeapInfo,
        block: u64,
    ) -> Option<u64> {
        if block < info.lo || block >= info.limit {
            return None;
        }
        HeapCore::block_size(engine, block)
    }

    /// `HeapReAlloc` on a created heap: in place when the block is already big
    /// enough, else allocate, copy `min(old, new)` and free.
    ///
    /// Returns `(address, old_size)`; `address == 0` means the allocation
    /// failed and the original block is still live, as Windows documents.
    pub fn created_heap_realloc(
        &mut self,
        engine: &mut dyn wie_cpu::CpuEngine,
        info: &CreatedHeapInfo,
        block: u64,
        new_size: u64,
    ) -> (u64, u64) {
        let Some(old_size) = Self::created_heap_size(engine, info, block) else {
            return (0, 0);
        };
        let rounded = round_up_size(new_size.max(1));
        if rounded == 0 {
            return (0, old_size);
        }
        // Shrinking (or growing inside the same class) stays where it is; the
        // header keeps the physical size so a later free lands on the right
        // class list.
        if rounded <= old_size {
            return (block, old_size);
        }
        if old_size > LARGE_THRESHOLD && rounded <= info.max_block() {
            let current = Self::created_heap_info(engine, info.handle).unwrap_or(*info);
            let over_free = self
                .created
                .large_free
                .get_mut(&info.handle)
                .is_some_and(|free| free.extend(block, old_size, rounded));
            if over_free || current.core().extend(engine, block, old_size, rounded) {
                HeapCore::publish(engine, block, rounded);
                return (block, old_size);
            }
        }
        let (new_block, virgin) = self.created_heap_alloc(engine, info, new_size);
        if new_block == 0 {
            return (0, old_size);
        }
        let copy_len = usize::try_from(old_size.min(new_size)).unwrap_or(0);
        if virgin && copy_len == 0 {
            // Nothing to move into a block that is already zero.
            let _ = self.created_heap_free(engine, info, block);
            return (new_block, old_size);
        }
        if copy_len > 0 && !engine.mem_copy(new_block, block, copy_len) {
            let mut bytes = vec![0_u8; copy_len];
            if engine.mem_read(block, &mut bytes).is_ok() {
                drop(engine.mem_write(new_block, &bytes));
            }
        }
        let _ = self.created_heap_free(engine, info, block);
        (new_block, old_size)
    }

    /// `HeapDestroy`: invalidate the magic, then release the whole arena.
    ///
    /// The magic goes first, so a stub that still holds the handle falls back to
    /// the host and fails cleanly there instead of reading released memory.
    /// Returns `false` for a handle this heap registry does not own.
    pub fn destroy_created_heap(
        &mut self,
        engine: &mut dyn wie_cpu::CpuEngine,
        handle: u64,
    ) -> bool {
        let Some(info) = Self::created_heap_info(engine, handle) else {
            return false;
        };
        drop(write_u64(engine, handle + HEAP_CTL_MAGIC_OFFSET, 0));
        let window = info.window_end.saturating_sub(info.lo);
        // Decommit rather than release: the arena is a run inside the window's
        // one reservation, so the host frames go back but the address range
        // stays ours for the next heap.
        if let Ok(len) = usize::try_from(info.limit.saturating_sub(info.lo)) {
            drop(engine.virtual_free(info.lo, len, wie_cpu::MEM_DECOMMIT));
        }
        self.created.return_arena(info.lo, window);
        let zeros = vec![0_u8; usize::try_from(HEAP_CTL_BLOCK_SIZE).unwrap_or(0x1000)];
        drop(engine.mem_write(handle, &zeros));
        self.created.handles.retain(|live| *live != handle);
        drop(self.created.large_free.remove(&handle));
        true
    }

    /// Walk a heap's 24 size-class lists, checking every block is inside the
    /// heap and marked free.
    ///
    /// `HeapValidate`'s whole check. A visited set is not needed: each list is
    /// walked by following block links, bounded by the number of blocks the
    /// arena could hold, so a cycle ends the walk instead of the host.
    pub fn validate_lists(
        engine: &mut dyn wie_cpu::CpuEngine,
        ctrl: u64,
        lo: u64,
        hi: u64,
    ) -> bool {
        let core = HeapCore::new(ctrl, lo, hi);
        let budget = hi.saturating_sub(lo) / 16;
        for class in 0..HEAP_SIZE_CLASS_COUNT {
            let Some(cell) = core.head_cell_va(class) else {
                return false;
            };
            let Some((mut head, _)) = HeapCore::read_cell(engine, cell) else {
                return false;
            };
            let mut steps = 0_u64;
            while head != 0 {
                steps = steps.saturating_add(1);
                if steps > budget {
                    return false;
                }
                if head < lo || head >= hi {
                    return false;
                }
                let Some(size) = read_u64(engine, head.wrapping_sub(HEAP_BLOCK_HEADER_SIZE)).ok()
                else {
                    return false;
                };
                // A block on a free list carries the freed marker, not its size.
                if size != 0 {
                    return false;
                }
                let Some(next) = read_u64(engine, head).ok() else {
                    return false;
                };
                head = next;
            }
        }
        true
    }
}

/// The lock-free allocator core shared by every guest heap.
///
/// One control block (`ctrl`), the lowest address of its arena (`lo`) and the
/// highest committed address (`hi`). The process heap and every `HeapCreate`
/// heap carry the same core at the same offsets, so the in-guest stubs and the
/// host handlers run one implementation: the only difference is where the
/// three addresses came from (layout constants for the process heap, the
/// control block's own tail for a created heap).
///
/// `hi` bounds both the bump cursor and the free-list heads. For the process
/// heap it is the fixed arena end; for a created heap it is the current commit
/// top, which growth raises (under the caller's lock — every host path through
/// here already holds the heap shard, and the stubs never grow).
#[derive(Debug, Clone, Copy)]
pub struct HeapCore {
    /// Guest VA of the control block (bump cursor at `ctrl + 0`).
    pub ctrl: u64,
    /// Lowest address a block of this heap can have.
    pub lo: u64,
    /// Exclusive end of the committed part of the arena.
    pub hi: u64,
}

impl HeapCore {
    /// A core over `[lo, hi)` whose metadata lives at `ctrl`.
    #[must_use]
    pub fn new(ctrl: u64, lo: u64, hi: u64) -> Self {
        Self { ctrl, lo, hi }
    }

    /// Guest VA of the `{ head, tag }` cell for `class`.
    fn head_cell_va(&self, class: usize) -> Option<u64> {
        let class_u64 = u64::try_from(class).ok()?;
        self.ctrl
            .checked_add(HEAP_CTRL_HEAD_BASE)?
            .checked_add(class_u64.checked_mul(HEAP_CTRL_HEAD_STRIDE)?)
    }

    /// Read a `{ head, tag }` cell; `None` when the cell is not readable.
    pub fn read_cell(engine: &mut dyn wie_cpu::CpuEngine, cell: u64) -> Option<(u64, u64)> {
        let mut bytes = [0_u8; 16];
        engine.mem_read(cell, &mut bytes).ok()?;
        let head = u64::from_le_bytes(bytes.get(..8)?.try_into().ok()?);
        let tag = u64::from_le_bytes(bytes.get(8..)?.try_into().ok()?);
        Some((head, tag))
    }

    /// Pack a `{ head, tag }` pair the way `cmpxchg16b` sees it: the low quadword
    /// (the pointer) first.
    fn cell_word(head: u64, tag: u64) -> u128 {
        u128::from(head) | (u128::from(tag) << 64)
    }

    /// Swap `{ head, tag }` for `{ new_head, tag + 1 }` on `cell`.
    ///
    /// `Ok(true)` means the swap happened, `Ok(false)` that someone else moved
    /// the cell first, and `Err` that this engine cannot make the access atomic
    /// at all — which only happens for the mock engines in tests, never for a
    /// backend that also runs the in-guest stubs.
    pub fn cas_cell(
        engine: &mut dyn wie_cpu::CpuEngine,
        cell: u64,
        expected: (u64, u64),
        new_head: u64,
    ) -> Result<bool, wie_cpu::CpuError> {
        let expected_word = Self::cell_word(expected.0, expected.1);
        let new_word = Self::cell_word(new_head, expected.1.wrapping_add(1));
        engine
            .mem_atomic_cas_u128(cell, expected_word, new_word)
            .map(|(swapped, _)| swapped)
    }

    /// Pull the free-list head for `class` off its `{ head, tag }` cell.
    ///
    /// `None` means "nothing to take" — an empty list, a head that is not a
    /// block in this heap (treating that as empty rather than dereferencing it
    /// keeps a corrupt cell from becoming a wild read), or a CAS loop that lost
    /// [`HEAP_POP_CAS_ATTEMPTS`] times in a row.
    pub fn pop(&self, engine: &mut dyn wie_cpu::CpuEngine, class: usize) -> Option<u64> {
        let cell = self.head_cell_va(class)?;
        let mut attempts = 0_u32;
        loop {
            attempts = attempts.saturating_add(1);
            let (head, tag) = Self::read_cell(engine, cell)?;
            if head == 0 {
                return None;
            }
            if head < self.lo || head >= self.hi {
                tracing::warn!(
                    head = format_args!("{head:#x}"),
                    class,
                    "guest heap freelist head outside the arena: treating the class as empty"
                );
                return None;
            }
            let next = read_u64(engine, head).unwrap_or(0);
            match Self::cas_cell(engine, cell, (head, tag), next) {
                Ok(true) => return Some(head),
                Ok(false) => {}
                Err(_) => {
                    // No atomics on this engine (a test mock): store the new
                    // head directly. Nothing else can be racing this cell —
                    // the in-guest stub only ever runs on a real backend.
                    let word = Self::cell_word(next, tag.wrapping_add(1));
                    drop(engine.mem_write(cell, &word.to_le_bytes()));
                    return Some(head);
                }
            }
            if attempts >= HEAP_POP_CAS_ATTEMPTS {
                tracing::warn!(
                    attempts,
                    class,
                    "guest heap freelist pop gave up; allocating virgin space instead"
                );
                return None;
            }
            if attempts.is_multiple_of(HEAP_CAS_YIELD_INTERVAL) {
                std::thread::yield_now();
            } else {
                std::hint::spin_loop();
            }
        }
    }

    /// Push the chain `[chain_head … chain_tail]` onto `class`'s free list.
    ///
    /// One `cmpxchg16b` for the whole chain: the tail's link is spliced onto the
    /// head that was live at the swap, so a chain of any length costs one atomic.
    /// Returns `false` only when the cell is not writable at all.
    pub fn push_chain(
        &self,
        engine: &mut dyn wie_cpu::CpuEngine,
        class: usize,
        chain_head: u64,
        chain_tail: u64,
    ) -> bool {
        let Some(cell) = self.head_cell_va(class) else {
            return false;
        };
        let mut attempts = 0_u32;
        loop {
            attempts = attempts.saturating_add(1);
            let Some((head, tag)) = Self::read_cell(engine, cell) else {
                return false;
            };
            // The splice, rewritten on every attempt: after a failed CAS the
            // chain has to follow the head that actually won.
            if write_u64(engine, chain_tail, head).is_err() {
                return false;
            }
            match Self::cas_cell(engine, cell, (head, tag), chain_head) {
                Ok(true) => return true,
                Ok(false) => {}
                Err(_) => {
                    let word = Self::cell_word(chain_head, tag.wrapping_add(1));
                    return engine.mem_write(cell, &word.to_le_bytes()).is_ok();
                }
            }
            if attempts.is_multiple_of(HEAP_CAS_YIELD_INTERVAL) {
                std::thread::yield_now();
            } else {
                std::hint::spin_loop();
            }
        }
    }

    /// Reserve `rounded` bytes of virgin space, advancing the bump cursor.
    ///
    /// The CAS makes the end-of-arena check and the reservation one step, so two
    /// allocators can never be handed the same range. `None` is out of committed
    /// space — the caller reports `HeapAlloc` failure exactly as Windows does at
    /// commit exhaustion, or grows a created heap and retries.
    pub fn bump(&self, engine: &mut dyn wie_cpu::CpuEngine, rounded: u64) -> Option<u64> {
        let bump_va = self.ctrl.checked_add(HEAP_CTRL_BUMP_OFFSET)?;
        let mut attempts = 0_u32;
        loop {
            attempts = attempts.saturating_add(1);
            let cursor = read_u64(engine, bump_va).ok()?;
            // A cursor outside the arena is a control block that was never
            // initialised (all zeros) or a corrupt one: start from the base
            // rather than failing, and never from a value past the end. One at the
            // end is a full arena.
            let start = if cursor >= self.lo && cursor <= self.hi {
                cursor
            } else {
                self.lo
            };
            let pre = start.checked_add(HEAP_BLOCK_HEADER_SIZE)?;
            let payload = pre.wrapping_add(HEAP_PAYLOAD_ALIGN - 1) & !(HEAP_PAYLOAD_ALIGN - 1);
            let end = payload.checked_add(rounded)?;
            if end > self.hi || end < payload {
                return None;
            }
            match engine.mem_atomic_cas_u64(bump_va, cursor, end) {
                Ok((true, _)) => return Some(payload),
                Ok((false, _)) => {}
                Err(_) => {
                    // Test mocks only: no atomics, and no guest stub to race.
                    drop(write_u64(engine, bump_va, end));
                    return Some(payload);
                }
            }
            if attempts.is_multiple_of(HEAP_CAS_YIELD_INTERVAL) {
                std::thread::yield_now();
            } else {
                std::hint::spin_loop();
            }
        }
    }

    /// Grow the block at `address` over the virgin space after it, which works
    /// only while it is the last block handed out.
    pub fn extend(
        &self,
        engine: &mut dyn wie_cpu::CpuEngine,
        address: u64,
        old_size: u64,
        rounded: u64,
    ) -> bool {
        let old_end = address.saturating_add(old_size);
        let end = address.saturating_add(rounded);
        if end > self.hi {
            return false;
        }
        let bump_va = self.ctrl.saturating_add(HEAP_CTRL_BUMP_OFFSET);
        matches!(
            engine.mem_atomic_cas_u64(bump_va, old_end, end),
            Ok((true, _))
        )
    }

    /// Write the size header a block carries at `payload - 8`.
    pub fn publish(engine: &mut dyn wie_cpu::CpuEngine, address: u64, rounded: u64) {
        drop(write_u64(
            engine,
            address.wrapping_sub(HEAP_BLOCK_HEADER_SIZE),
            rounded,
        ));
    }

    /// The size header of a block, or `None` when it has none (`0` is the
    /// freed marker, and a block below the first header cannot have one).
    pub fn block_size(engine: &mut dyn wie_cpu::CpuEngine, address: u64) -> Option<u64> {
        if address < HEAP_BLOCK_HEADER_SIZE {
            return None;
        }
        let size = read_u64(engine, address.wrapping_sub(HEAP_BLOCK_HEADER_SIZE)).ok()?;
        (size != 0).then_some(size)
    }
}

/// Rounds a user size up to the next size class (or 16-byte alignment for large).
#[inline]
fn round_up_size(size: u64) -> u64 {
    let size = size.max(1);
    if size <= LARGE_THRESHOLD {
        let class = size_class_index(size);
        SIZE_CLASSES.get(class).copied().unwrap_or(0)
    } else {
        size.wrapping_add(HEAP_PAYLOAD_ALIGN - 1) & !(HEAP_PAYLOAD_ALIGN - 1)
    }
}

/// Index of the smallest size class that fits `size` (size already ≥ 1).
#[inline]
fn size_class_index(size: u64) -> usize {
    // Linear scan is fine for 24 classes; branchy binary search not worth it.
    for (i, &class_size) in SIZE_CLASSES.iter().enumerate() {
        if size <= class_size {
            return i;
        }
    }
    HEAP_SIZE_CLASS_COUNT - 1
}

/// Put `bytes` in a new block of the process heap, where the guest frees it like
/// one of its own. 0 when the heap is full.
pub(crate) fn alloc_bytes(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &crate::WinApiState,
    bytes: &[u8],
) -> anyhow::Result<u64> {
    let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX).max(16);
    let block = state
        .heap_state
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .alloc_coherent(engine, size);
    if block != 0 {
        engine.mem_write(block, bytes)?;
    }
    Ok(block)
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use wie_cpu::guest_layout::{
        HEAP_BLOCK_HEADER_SIZE, HEAP_CTL_BLOCK_SIZE, HEAP_CTL_WINDOW_BASE, HEAP_CTL_WINDOW_SIZE,
        HEAP_CTRL_HEAD_BASE, HEAP_CTRL_HEAD_STRIDE, HEAP_NO_SERIALIZE, HEAP_TCACHE_CAP,
        HEAP_TCACHE_COUNT_OFFSET, HEAP_TCACHE_ENTRY_STRIDE, HEAP_TCACHE_HEAD_OFFSET,
        HEAP_TCACHE_TAIL_OFFSET, HEAP_ZERO_MEMORY,
    };
    use wie_cpu::{CpuEngine, IcedCpu};

    const HEAP_BASE: u64 = 0x1000_0000;
    const HEAP_SIZE: usize = 0x4_0000;
    const CTRL_BASE: u64 = 0x1002_0000;
    const TCACHE_BASE: u64 = 0x1003_0000;
    const STUB_EXTENDED_THRESHOLD: u64 = wie_cpu::guest_layout::LARGE_THRESHOLD;

    #[test]
    fn freelist_reuses_blocks() {
        let mut heap = GuestHeap::new(0x1000, 0x1000 + 1024 * 1024);
        let first = heap.alloc(32);
        let second = heap.alloc(32);
        assert_ne!(first, 0);
        assert_ne!(second, 0);
        assert_ne!(first, second);
        assert!(heap.free(first));
        let third = heap.alloc(32);
        assert_eq!(third, first, "freed 32-byte block must be reused");
        assert!(heap.free(second));
        assert!(heap.free(third));
        assert_eq!(heap.live_count(), 0);
    }

    #[test]
    fn virgin_flag_marks_bump_blocks_only() {
        let mut heap = GuestHeap::new(0x1000, 0x1000 + 1024 * 1024);
        let (a, virgin_a) = heap.alloc_virgin(32);
        assert_ne!(a, 0);
        assert!(virgin_a, "a block from the bump cursor was never written");
        assert!(heap.free(a));
        let (b, virgin_b) = heap.alloc_virgin(32);
        assert_eq!(b, a, "the freed block is reused");
        assert!(!virgin_b, "a recycled block holds the previous contents");
    }

    #[test]
    fn free_unknown_is_false() {
        let mut heap = GuestHeap::new(0x1000, 0x2000);
        assert!(!heap.free(0x1234));
        assert!(!heap.free(0));
    }

    #[test]
    fn size_of_tracks_allocation() {
        let mut heap = GuestHeap::new(0x1000, 0x1000 + 64 * 1024);
        let allocated = heap.alloc(100);
        assert_eq!(heap.size_of(allocated), Some(128)); // rounded to class
        heap.free(allocated);
        assert_eq!(heap.size_of(allocated), None);
    }

    /// A guest heap over one 64 KiB arena, a control page and a thread-cache
    /// page, with the shared control block attached and the bump cursor at the
    /// arena base.
    fn shared_heap() -> (IcedCpu, GuestHeap) {
        let mut engine = IcedCpu::open_x86_64();
        engine
            .mem_map(HEAP_BASE, HEAP_SIZE, wie_cpu::RwxPerms::READ_WRITE)
            .expect("map heap arena");
        engine
            .mem_map(CTRL_BASE, 0x1000, wie_cpu::RwxPerms::READ_WRITE)
            .expect("map control page");
        engine
            .mem_map(TCACHE_BASE, 0x1000, wie_cpu::RwxPerms::READ_WRITE)
            .expect("map thread cache page");
        let mut ctrl = vec![0_u8; 0x400];
        ctrl[..8].copy_from_slice(&HEAP_BASE.to_le_bytes());
        engine
            .mem_write(CTRL_BASE, &ctrl)
            .expect("seed control block");
        let mut heap = GuestHeap::new(HEAP_BASE, HEAP_BASE + HEAP_SIZE as u64);
        heap.attach_guest_control(CTRL_BASE);
        (engine, heap)
    }

    fn head_cell(class: usize) -> u64 {
        CTRL_BASE + HEAP_CTRL_HEAD_BASE + HEAP_CTRL_HEAD_STRIDE * class as u64
    }

    fn read_cell(engine: &mut IcedCpu, class: usize) -> (u64, u64) {
        GuestHeap::read_cell(engine, head_cell(class)).expect("read head cell")
    }

    /// A host allocation takes virgin space, and the block that follows it is
    /// where the bump cursor says it should be — the layout the guest stub and
    /// the host must agree on down to the 8-byte header.
    #[test]
    fn host_allocation_bumps_and_writes_the_size_header() {
        let (mut engine, mut heap) = shared_heap();
        let block = heap.alloc_coherent(&mut engine, 32);
        // Header first, then a 16-byte-aligned payload: the arena base is
        // already aligned, so the eight-byte header pushes the payload out.
        assert_eq!(block, HEAP_BASE + 16, "header then aligned payload");
        assert_eq!(block - HEAP_BLOCK_HEADER_SIZE, HEAP_BASE + 8, "header slot");
        let header = read_u64(&mut engine, block - HEAP_BLOCK_HEADER_SIZE).expect("header");
        assert_eq!(header, 32, "the class size, not the requested size");
        assert_eq!(
            read_u64(&mut engine, CTRL_BASE).expect("bump cursor"),
            block + 32,
            "the cursor advanced past the block"
        );
    }

    /// Alloc → free puts the block on the class's shared head and bumps the tag;
    /// the next allocation pops it back through the same cell.
    #[test]
    fn shared_free_list_round_trips_through_the_control_block() {
        let (mut engine, mut heap) = shared_heap();
        let block = heap.alloc_coherent(&mut engine, 32);
        assert!(heap.free_coherent(&mut engine, block));
        let class = size_class_index(32);
        let (head, tag) = read_cell(&mut engine, class);
        assert_eq!(head, block, "the freed block is the class head");
        assert_eq!(tag, 1, "the push bumped the ABA tag once");
        assert_eq!(
            read_u64(&mut engine, block - HEAP_BLOCK_HEADER_SIZE).expect("header"),
            0,
            "a freed block's header is the double-free marker"
        );

        let again = heap.alloc_coherent(&mut engine, 32);
        assert_eq!(again, block, "the pop takes the block the free pushed");
        let (head, tag) = read_cell(&mut engine, class);
        assert_eq!(head, 0, "the list is empty again");
        assert_eq!(tag, 2, "the pop bumped the tag");
    }

    /// A chain push is one splice: three blocks arrive as a list, and popping
    /// walks them newest-first.
    #[test]
    fn chain_push_and_pop_preserve_the_list() {
        let (mut engine, mut heap) = shared_heap();
        let a = heap.alloc_coherent(&mut engine, 48);
        let b = heap.alloc_coherent(&mut engine, 48);
        let c = heap.alloc_coherent(&mut engine, 48);
        assert!(a != 0 && b != 0 && c != 0);
        let class = size_class_index(48);
        // Build the chain a -> b -> c the way a flushed cache would: the tail's
        // link is the list head, each block links to the next.
        write_u64(&mut engine, c, 0).expect("terminate chain");
        write_u64(&mut engine, b, c).expect("link b");
        write_u64(&mut engine, a, b).expect("link a");
        assert!(heap.push_chain(&mut engine, CTRL_BASE, class, a, c));
        let (head, tag) = read_cell(&mut engine, class);
        assert_eq!(head, a);
        assert_eq!(tag, 1, "one push of three blocks is one tag bump");

        assert_eq!(heap.pop_shared(&mut engine, CTRL_BASE, class), Some(a));
        assert_eq!(heap.pop_shared(&mut engine, CTRL_BASE, class), Some(b));
        assert_eq!(heap.pop_shared(&mut engine, CTRL_BASE, class), Some(c));
        assert_eq!(heap.pop_shared(&mut engine, CTRL_BASE, class), None);
    }

    /// The tag is what makes the CAS ABA-safe: a pop that observes a {head, tag}
    /// pair which has since changed must fail and retry rather than splice a
    /// live block into the list.
    #[test]
    fn a_stale_tag_fails_the_compare_and_swap() {
        let (mut engine, mut heap) = shared_heap();
        let block = heap.alloc_coherent(&mut engine, 64);
        assert!(heap.free_coherent(&mut engine, block));
        let cell = head_cell(size_class_index(64));
        let (head, tag) = GuestHeap::read_cell(&mut engine, cell).expect("cell");
        // A truthful swap succeeds.
        assert!(
            GuestHeap::cas_cell(&mut engine, cell, (head, tag), 0).expect("cas"),
            "the live pair is the expected pair"
        );
        // Replaying the same stale pair cannot resurrect a block that is gone.
        assert!(
            !GuestHeap::cas_cell(&mut engine, cell, (head, tag), block).expect("cas"),
            "a stale head/tag pair must fail"
        );
    }

    /// Every block is handed out at most once: allocate the arena dry, then
    /// check the addresses are distinct and the next allocation fails cleanly
    /// instead of reusing one.
    #[test]
    fn the_arena_is_never_handed_out_twice() {
        let (mut engine, mut heap) = shared_heap();
        let mut seen = foldhash::HashSet::default();
        let mut addr = heap.alloc_coherent(&mut engine, 256);
        while addr != 0 {
            assert!(seen.insert(addr), "block {addr:#x} handed out twice");
            addr = heap.alloc_coherent(&mut engine, 256);
        }
        assert!(
            seen.len() > 200,
            "the arena should have served hundreds of blocks, got {}",
            seen.len()
        );
        // Freeing them all puts each back exactly once, and the next alloc pops
        // one of them rather than failing.
        for block in &seen {
            assert!(heap.free_coherent(&mut engine, *block), "free {block:#x}");
        }
        let reused = heap.alloc_coherent(&mut engine, 256);
        assert!(seen.contains(&reused), "a freed block is reused");
    }

    /// `flush_thread_cache` returns every block a thread left behind, in one
    /// push per class, and clears the entries so the block can be recycled.
    #[test]
    fn flushing_a_thread_cache_returns_every_block() {
        let (mut engine, mut heap) = shared_heap();
        let small = heap.alloc_coherent(&mut engine, 32);
        let medium = heap.alloc_coherent(&mut engine, 256);
        assert!(small != 0 && medium != 0);
        let small_entry = TCACHE_BASE + HEAP_TCACHE_ENTRY_STRIDE * size_class_index(32) as u64;
        let medium_entry = TCACHE_BASE + HEAP_TCACHE_ENTRY_STRIDE * size_class_index(256) as u64;
        // Two cached blocks per class, linked the way the stub caches them.
        let small_b = heap.alloc_coherent(&mut engine, 32);
        write_u64(&mut engine, small_b, 0).expect("terminate");
        write_u64(&mut engine, small, small_b).expect("link");
        write_u64(&mut engine, small_entry + HEAP_TCACHE_HEAD_OFFSET, small).expect("head");
        write_u64(&mut engine, small_entry + HEAP_TCACHE_TAIL_OFFSET, small_b).expect("tail");
        write_u64(&mut engine, small_entry + HEAP_TCACHE_COUNT_OFFSET, 2).expect("count");
        write_u64(&mut engine, medium, 0).expect("terminate");
        write_u64(&mut engine, medium_entry + HEAP_TCACHE_HEAD_OFFSET, medium).expect("head");
        write_u64(&mut engine, medium_entry + HEAP_TCACHE_TAIL_OFFSET, medium).expect("tail");
        write_u64(&mut engine, medium_entry + HEAP_TCACHE_COUNT_OFFSET, 1).expect("count");

        assert_eq!(heap.flush_thread_cache(&mut engine, TCACHE_BASE), 3);
        assert_eq!(
            read_cell(&mut engine, size_class_index(32)).0,
            small,
            "the class head is the flushed chain"
        );
        assert_eq!(read_cell(&mut engine, size_class_index(256)).0, medium);
        for entry in [small_entry, medium_entry] {
            for offset in [
                HEAP_TCACHE_HEAD_OFFSET,
                HEAP_TCACHE_TAIL_OFFSET,
                HEAP_TCACHE_COUNT_OFFSET,
            ] {
                assert_eq!(
                    read_u64(&mut engine, entry + offset).expect("entry"),
                    0,
                    "a flushed cache entry is empty"
                );
            }
        }
        // The blocks really are allocatable again, all three of them.
        let mut popped = foldhash::HashSet::default();
        for _ in 0..2 {
            let block = heap.alloc_coherent(&mut engine, 32);
            assert!(popped.insert(block), "each cached block pops once");
        }
        assert_eq!(popped, [small, small_b].into_iter().collect());
        let medium_again = heap.alloc_coherent(&mut engine, 256);
        assert_eq!(
            medium_again, medium,
            "the 256-byte block is back on its list"
        );
    }

    /// Four host threads allocating on one shared control block never see one
    /// block, and freeing them all takes effect: the blocks come back.
    ///
    /// Uniqueness is asserted on *simultaneously live* blocks only — a block
    /// recycled into another thread's hands after a free is not a double
    /// handout, it is the allocator working.
    #[test]
    fn concurrent_host_threads_never_share_a_live_block() {
        const THREADS: usize = 4;
        const PER_THREAD: usize = 64;
        let (engine, heap) = shared_heap();
        let allocated = std::sync::Arc::new(std::sync::Mutex::new(foldhash::HashSet::default()));
        let handles: Vec<_> = (0..THREADS)
            .map(|thread| {
                let mut engine = IcedCpu::new_shared(&engine);
                let mut heap = heap.clone();
                let allocated = std::sync::Arc::clone(&allocated);
                std::thread::spawn(move || {
                    let mut mine = Vec::new();
                    for _ in 0..PER_THREAD {
                        let block = heap.alloc_coherent(&mut engine, 64);
                        assert_ne!(block, 0, "thread {thread} ran out of heap");
                        mine.push(block);
                    }
                    {
                        let mut all = allocated.lock().expect("allocated set");
                        for block in &mine {
                            assert!(all.insert(*block), "block {block:#x} was handed out twice");
                        }
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().expect("host thread");
        }
        let live: Vec<u64> = allocated
            .lock()
            .expect("allocated set")
            .iter()
            .copied()
            .collect();
        assert_eq!(
            live.len(),
            THREADS * PER_THREAD,
            "every allocation was distinct"
        );

        // Every one of them goes back on a shared free list, and the next
        // allocation pops one of them rather than bumping past the arena.
        let mut engine = IcedCpu::new_shared(&engine);
        let mut heap = heap.clone();
        for block in &live {
            assert!(heap.free_coherent(&mut engine, *block), "free {block:#x}");
        }
        let reused = heap.alloc_coherent(&mut engine, 64);
        assert!(
            live.contains(&reused),
            "a freed block is what the next allocation takes"
        );
    }

    /// A large block never touches the guest free lists: it comes off the host's
    /// large list or the bump cursor, so the size headers stay the host's to
    /// write.
    #[test]
    fn large_blocks_bypass_the_shared_lists() {
        let (mut engine, mut heap) = shared_heap();
        let size = STUB_EXTENDED_THRESHOLD + 4096;
        let block = heap.alloc_coherent(&mut engine, size);
        assert_ne!(block, 0);
        assert_eq!(heap.size_of(block), Some(size));
        assert!(heap.free_coherent(&mut engine, block));
        // The class-sized cells are untouched by a large free.
        for class in 0..HEAP_SIZE_CLASS_COUNT {
            assert_eq!(read_cell(&mut engine, class), (0, 0));
        }
        let again = heap.alloc_coherent(&mut engine, size);
        assert_eq!(again, block, "the large block is reused from the host list");
    }

    /// Splitting a free large block must leave room for the second half's size
    /// header: it used to land on the last 8 bytes of the first half.
    #[test]
    fn a_split_large_block_keeps_its_last_bytes() {
        let (mut engine, mut heap) = shared_heap();
        let half = LARGE_THRESHOLD + 16;
        let whole = heap.alloc_coherent(&mut engine, 2 * half + LARGE_THRESHOLD);
        assert_ne!(whole, 0);
        assert!(heap.free_coherent(&mut engine, whole));
        let first = heap.alloc_coherent(&mut engine, half);
        assert_eq!(first, whole, "the free block is split");
        engine
            .mem_write(first + half - 8, &[0xA5; 8])
            .expect("fill the tail");
        let second = heap.alloc_coherent(&mut engine, half);
        assert!(second > first && second < whole + 2 * half + LARGE_THRESHOLD);
        let mut tail = [0_u8; 8];
        engine
            .mem_read(first + half - 8, &mut tail)
            .expect("read the tail");
        assert_eq!(tail, [0xA5; 8]);
    }

    /// Free neighbours become one block, and a block grows over the free one
    /// after it, keeping room for the rest's size header.
    #[test]
    fn free_large_blocks_merge_and_are_grown_over() {
        let mut free = LargeFree::default();
        free.put(0x1000, 0x100);
        free.put(0x1220, 0x100);
        free.put(0x1110, 0x100);
        assert_eq!(free.0, BTreeMap::from([(0x1000, 0x320)]));
        assert_eq!(free.take(0x400), None);
        assert_eq!(free.take(0x100), Some(0x1000));
        assert_eq!(free.0, BTreeMap::from([(0x1110, 0x210)]));
        assert!(!free.extend(0x1000, 0x100, 0x330));
        assert!(!free.extend(0x1000, 0xF0, 0x110));
        assert!(free.extend(0x1000, 0x100, 0x200));
        assert_eq!(free.0, BTreeMap::from([(0x1210, 0x110)]));
        assert!(free.extend(0x1000, 0x200, 0x320));
        assert!(free.0.is_empty());
    }

    /// An array grown one entry at a time, as `cmd`'s `dir` does, must not eat
    /// the arena, on the process heap or on a created one.
    #[test]
    fn growing_a_large_block_in_small_steps_stays_in_place() {
        let (mut engine, mut heap) = shared_heap();
        let mut size = LARGE_THRESHOLD + 16;
        let block = heap.alloc_coherent(&mut engine, size);
        engine.mem_write(block, &[0x5A; 16]).expect("seed");
        for _ in 0..40 {
            let old = size;
            size += 592;
            let grown = heap
                .realloc_coherent(&mut engine, block, size)
                .expect("realloc");
            assert_eq!(grown, (block, old));
            assert_eq!(heap.size_from_header(&mut engine, block), Some(size));
        }
        let after = heap.alloc_coherent(&mut engine, 32);
        assert!(after >= block + size, "the next block starts past the end");

        let handle = heap
            .create_heap(&mut engine, 0, 0, 0)
            .expect("create a heap");
        let info = GuestHeap::created_heap_info(&mut engine, handle).expect("info");
        let old = LARGE_THRESHOLD + 16;
        let (block, _) = heap.created_heap_alloc(&mut engine, &info, old);
        assert_eq!(
            heap.created_heap_realloc(&mut engine, &info, block, old + 592),
            (block, old)
        );
        assert_eq!(HeapCore::block_size(&mut engine, block), Some(old + 592));
    }

    /// A heap full to its last byte grows; it does not start over at its base.
    #[test]
    fn a_created_heap_filled_exactly_grows_past_its_blocks() {
        let mut engine = IcedCpu::open_x86_64();
        let mut heap = GuestHeap::new(0x1000_0000, 0x1000_0000 + 0x1_0000);
        let handle = heap.create_heap(&mut engine, 0, 0, 0).expect("a heap");
        let info = GuestHeap::created_heap_info(&mut engine, handle).expect("info");
        let (first, _) =
            heap.created_heap_alloc(&mut engine, &info, HEAP_SEGMENT_GROW - HEAP_PAYLOAD_ALIGN);
        assert_eq!(read_u64(&mut engine, handle).expect("cursor"), info.limit);
        let (second, _) = heap.created_heap_alloc(&mut engine, &info, 32);
        assert!(first != 0 && second > info.limit);
        // One request bigger than a growth step.
        let (big, _) = heap.created_heap_alloc(&mut engine, &info, 5 * HEAP_SEGMENT_GROW);
        assert!(big > second);
        assert!(heap.created_heap_free(&mut engine, &info, big));
    }

    /// A created heap: the handle is its control block's VA, the arena is
    /// reserved by the create, and a block is published with the same 8-byte
    /// size header the process heap writes — so `HeapSize`, `HeapFree` and the
    /// in-guest stubs all read one block format.
    #[test]
    fn created_heap_allocates_and_frees_through_its_own_control_block() {
        let mut engine = IcedCpu::open_x86_64();
        let mut heap = GuestHeap::new(0x1000_0000, 0x1000_0000 + 0x1_0000);
        let handle = heap
            .create_heap(&mut engine, HEAP_ZERO_MEMORY, 0, 0)
            .expect("create a growable heap");
        assert!(
            handle >= HEAP_CTL_WINDOW_BASE && handle < HEAP_CTL_WINDOW_BASE + HEAP_CTL_WINDOW_SIZE,
            "the handle is a control block inside the window"
        );
        assert_eq!(
            handle % HEAP_CTL_BLOCK_SIZE,
            0,
            "control blocks are page-aligned"
        );
        let info = GuestHeap::created_heap_info(&mut engine, handle).expect("live created heap");
        assert!(info.growable());
        assert_eq!(
            info.flags, HEAP_ZERO_MEMORY,
            "the default flags are recorded"
        );
        assert!(info.limit > info.lo && info.window_end > info.limit);
        assert_eq!(
            read_u64(&mut engine, handle).expect("bump cursor"),
            info.lo,
            "the bump cursor starts at the arena base, as the process heap's does"
        );

        let (block, virgin) = heap.created_heap_alloc(&mut engine, &info, 32);
        assert!(virgin, "the first allocation comes off the bump cursor");
        assert!(block > info.lo && block < info.limit);
        assert_eq!(HeapCore::block_size(&mut engine, block), Some(32));
        assert_eq!(
            GuestHeap::created_heap_size(&mut engine, &info, block),
            Some(32)
        );

        assert!(heap.created_heap_free(&mut engine, &info, block));
        assert_eq!(
            HeapCore::block_size(&mut engine, block),
            None,
            "a freed block carries the freed marker, not its size"
        );
        let class = size_class_index(32);
        let core = HeapCore::new(info.handle, info.lo, info.limit);
        let (head, tag) = HeapCore::read_cell(&mut engine, core.head_cell_va(class).expect("cell"))
            .expect("class cell");
        assert_eq!(head, block, "the block is the class head");
        assert_eq!(tag, 1, "one push");

        // The freed block comes back off the list, not off the bump cursor.
        let (again, virgin_again) = heap.created_heap_alloc(&mut engine, &info, 32);
        assert_eq!(again, block);
        assert!(
            !virgin_again,
            "a recycled block holds the previous contents"
        );
    }

    /// A fixed-size heap stops at its maximum: the arena is exactly
    /// `dwMaximumSize`, and a request above a fixed heap's block limit is
    /// refused even when the arena would fit it.
    #[test]
    fn a_fixed_heap_refuses_blocks_past_its_maximum() {
        let mut engine = IcedCpu::open_x86_64();
        let mut heap = GuestHeap::new(0x1000_0000, 0x1000_0000 + 0x1_0000);
        let handle = heap
            .create_heap(&mut engine, 0, 0x1_0000, 0x2_0000)
            .expect("create a fixed heap");
        let info = GuestHeap::created_heap_info(&mut engine, handle).expect("info");
        assert!(!info.growable());
        assert_eq!(info.max_size, 0x2_0000);
        assert_eq!(
            info.window_end - info.lo,
            0x2_0000,
            "a fixed heap reserves exactly its maximum"
        );

        let mut handed_out = 0_u32;
        loop {
            let (block, _) = heap.created_heap_alloc(&mut engine, &info, 4096);
            if block == 0 {
                break;
            }
            handed_out = handed_out.saturating_add(1);
            assert!(
                handed_out < 1024,
                "a 128 KiB fixed heap cannot serve 1024 4 KiB blocks"
            );
        }
        assert!(handed_out > 0, "the heap served blocks up to its maximum");
        assert_eq!(
            GuestHeap::created_heap_info(&mut engine, handle)
                .expect("info")
                .limit,
            info.limit,
            "a fixed heap never commits past its first window"
        );

        // Windows' fixed-heap block cap, independent of the arena.
        let (huge, _) = heap.created_heap_alloc(&mut engine, &info, HEAP_FIXED_MAX_BLOCK + 1);
        assert_eq!(huge, 0);
    }

    /// A growable heap commits more of its reserved window instead of failing:
    /// the stubs hand the request back when the bump reaches the committed top,
    /// and the host grows the arena and retries.
    #[test]
    fn a_growable_heap_commits_more_of_its_window() {
        let mut engine = IcedCpu::open_x86_64();
        let mut heap = GuestHeap::new(0x1000_0000, 0x1000_0000 + 0x1_0000);
        let handle = heap
            .create_heap(&mut engine, 0, 0, 0)
            .expect("create a growable heap");
        let info = GuestHeap::created_heap_info(&mut engine, handle).expect("info");
        let first_limit = info.limit;
        let mut blocks = Vec::new();
        // One MiB of 4 KiB blocks is the first segment; 300 of them walks past
        // it and forces one growth.
        for index in 0..300 {
            let (block, _) = heap.created_heap_alloc(&mut engine, &info, 4096);
            assert_ne!(block, 0, "block {index} ran out of heap");
            blocks.push(block);
        }
        let grown = GuestHeap::created_heap_info(&mut engine, handle).expect("info");
        assert!(
            grown.limit > first_limit,
            "the heap committed a segment past {first_limit:#x}"
        );
        assert!(
            grown.limit <= grown.window_end,
            "growth stays inside the reservation"
        );
        // Every block is distinct and inside the committed arena.
        let mut unique = foldhash::HashSet::default();
        for block in &blocks {
            assert!(*block >= grown.lo && *block < grown.limit);
            assert!(unique.insert(*block), "block {block:#x} handed out twice");
        }
    }

    /// `HeapReAlloc` on a created heap shrinks in place and moves (alloc, copy,
    /// free) only when it has to.
    #[test]
    fn created_heap_realloc_shrinks_in_place_and_moves_otherwise() {
        let mut engine = IcedCpu::open_x86_64();
        let mut heap = GuestHeap::new(0x1000_0000, 0x1000_0000 + 0x1_0000);
        let handle = heap
            .create_heap(&mut engine, 0, 0, 0)
            .expect("create a heap");
        let info = GuestHeap::created_heap_info(&mut engine, handle).expect("info");
        let (block, _) = heap.created_heap_alloc(&mut engine, &info, 64);
        assert_ne!(block, 0);
        let pattern: Vec<u8> = (0..64_u8).collect();
        engine.mem_write(block, &pattern).expect("seed block");

        let (same, old) = heap.created_heap_realloc(&mut engine, &info, block, 32);
        assert_eq!(same, block, "a shrink stays in place");
        assert_eq!(old, 64);

        let (moved, old_moved) = heap.created_heap_realloc(&mut engine, &info, block, 4096);
        assert_ne!(moved, 0);
        assert_ne!(moved, block, "a grow past the class moves");
        assert_eq!(old_moved, 64);
        assert_eq!(
            HeapCore::block_size(&mut engine, block),
            None,
            "the original block is free again"
        );
        let mut copied = [0_u8; 64];
        engine.mem_read(moved, &mut copied).expect("read copy");
        assert_eq!(copied, pattern.as_slice(), "the contents came along");
    }

    /// `HeapDestroy` invalidates the handle before it releases the arena, and the
    /// registry stops reporting it.
    #[test]
    fn destroying_a_created_heap_invalidates_its_handle() {
        let mut engine = IcedCpu::open_x86_64();
        let mut heap = GuestHeap::new(0x1000_0000, 0x1000_0000 + 0x1_0000);
        let handle = heap
            .create_heap(&mut engine, 0, 0, 0)
            .expect("create a heap");
        assert_eq!(heap.created().handles(), &[handle]);
        let info = GuestHeap::created_heap_info(&mut engine, handle).expect("info");
        assert_ne!(heap.created_heap_alloc(&mut engine, &info, 64).0, 0);

        assert!(heap.destroy_created_heap(&mut engine, handle));
        assert!(heap.created().handles().is_empty());
        assert!(
            GuestHeap::created_heap_info(&mut engine, handle).is_none(),
            "a destroyed handle no longer names a heap"
        );
        // A second destroy is refused, not a double release.
        assert!(!heap.destroy_created_heap(&mut engine, handle));
    }

    /// Two heaps, two arenas, two sets of free lists: a block freed into one is
    /// invisible to the other, which is what makes the wrong-heap case
    /// detectable.
    #[test]
    fn created_heaps_are_independent() {
        let mut engine = IcedCpu::open_x86_64();
        let mut heap = GuestHeap::new(0x1000_0000, 0x1000_0000 + 0x1_0000);
        let first = heap.create_heap(&mut engine, 0, 0, 0).expect("first heap");
        let second = heap
            .create_heap(&mut engine, HEAP_NO_SERIALIZE, 0, 0)
            .expect("second heap");
        assert_eq!(heap.created().handles(), &[first, second]);
        let a = GuestHeap::created_heap_info(&mut engine, first).expect("first info");
        let b = GuestHeap::created_heap_info(&mut engine, second).expect("second info");
        assert_ne!(a.lo, b.lo, "each heap owns its own arena");
        let (block_a, _) = heap.created_heap_alloc(&mut engine, &a, 64);
        assert_ne!(block_a, 0);
        assert!(
            !heap.created_heap_free(&mut engine, &b, block_a),
            "a block of the first heap is not the second heap's to free"
        );
        assert!(heap.created_heap_free(&mut engine, &a, block_a));
        // The wrong-heap free left the block allocated on its own heap.
        assert_eq!(
            GuestHeap::created_heap_size(&mut engine, &a, block_a),
            None,
            "the block is back on the first heap's list"
        );
    }

    /// `HeapValidate`'s check: every class list holds blocks inside the arena
    /// that carry the freed marker, and a head pointing outside the arena is
    /// what a corrupt list looks like.
    #[test]
    fn validate_walks_every_class_list() {
        let (mut engine, mut heap) = shared_heap();
        let block = heap.alloc_coherent(&mut engine, 64);
        assert_ne!(block, 0);
        assert!(heap.free_coherent(&mut engine, block));
        let end = HEAP_BASE + HEAP_SIZE as u64;
        assert!(
            GuestHeap::validate_lists(&mut engine, CTRL_BASE, HEAP_BASE, end),
            "a heap with one freed block validates"
        );
        let class = size_class_index(64);
        let cell = head_cell(class);
        write_u64(&mut engine, cell, 0xdead_0000).expect("corrupt the class head");
        assert!(
            !GuestHeap::validate_lists(&mut engine, CTRL_BASE, HEAP_BASE, end),
            "a head outside the arena fails the walk"
        );
    }

    /// A cache entry at the cap is exactly what the stub flushes, so the entry
    /// the host reads back must be the chain the stub built.
    #[test]
    fn cache_cap_and_refill_are_consistent_with_the_stub() {
        assert!(HEAP_TCACHE_CAP >= 2);
        assert_eq!(HEAP_TCACHE_HEAD_OFFSET, 0);
        assert_eq!(HEAP_TCACHE_TAIL_OFFSET, 8);
        assert_eq!(HEAP_TCACHE_COUNT_OFFSET, 16);
        assert!(HEAP_TCACHE_ENTRY_STRIDE >= HEAP_TCACHE_COUNT_OFFSET + 8);
    }
}
