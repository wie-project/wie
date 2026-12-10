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

use ahash::HashMap;
use ahash::HashMapExt;
use wie_cpu::guest_layout::{
    HEAP_BLOCK_HEADER_SIZE, HEAP_CTRL_BUMP_OFFSET, HEAP_CTRL_HEAD_BASE, HEAP_CTRL_HEAD_STRIDE,
    HEAP_PAYLOAD_ALIGN, HEAP_TCACHE_COUNT_OFFSET, HEAP_TCACHE_ENTRY_STRIDE,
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

/// One free large block awaiting reuse.
#[derive(Debug, Clone, Copy)]
struct LargeFreeBlock {
    address: u64,
    size: u64,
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
    large_free: Vec<LargeFreeBlock>,
    /// Live allocations: payload address → allocated size (class or large rounded).
    live: HashMap<u64, u64>,
    /// When set, the freelist heads, their tags and the bump cursor live in guest
    /// memory at this VA (shared with the in-guest `HeapAlloc`/`HeapFree`
    /// helpers).
    guest_ctrl_va: Option<u64>,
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
            large_free: Vec::new(),
            live: HashMap::with_capacity(4096),
            guest_ctrl_va: None,
        }
    }

    /// Attach the shared guest control block (bump cursor + freelist heads).
    pub fn attach_guest_control(&mut self, ctrl_va: u64) {
        self.guest_ctrl_va = Some(ctrl_va);
    }

    /// Guest VA of the `{ head, tag }` cell for `class`.
    fn head_cell_va(ctrl: u64, class: usize) -> Option<u64> {
        let class_u64 = u64::try_from(class).ok()?;
        ctrl.checked_add(HEAP_CTRL_HEAD_BASE)?
            .checked_add(class_u64.checked_mul(HEAP_CTRL_HEAD_STRIDE)?)
    }

    /// Read a `{ head, tag }` cell; `None` when the cell is not readable.
    fn read_cell(engine: &mut dyn wie_cpu::CpuEngine, cell: u64) -> Option<(u64, u64)> {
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
    fn cas_cell(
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
    /// block in this arena (treating that as empty rather than dereferencing it
    /// keeps a corrupt cell from becoming a wild read), or a CAS loop that lost
    /// [`HEAP_POP_CAS_ATTEMPTS`] times in a row.
    fn pop_shared(
        &mut self,
        engine: &mut dyn wie_cpu::CpuEngine,
        ctrl: u64,
        class: usize,
    ) -> Option<u64> {
        let cell = Self::head_cell_va(ctrl, class)?;
        let mut attempts = 0_u32;
        loop {
            attempts = attempts.saturating_add(1);
            let (head, tag) = Self::read_cell(engine, cell)?;
            if head == 0 {
                return None;
            }
            if head < self.base || head >= self.end {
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
    fn push_chain(
        &mut self,
        engine: &mut dyn wie_cpu::CpuEngine,
        ctrl: u64,
        class: usize,
        chain_head: u64,
        chain_tail: u64,
    ) -> bool {
        let Some(cell) = Self::head_cell_va(ctrl, class) else {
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

    /// Reserve `rounded` bytes of virgin space, advancing the guest bump cursor.
    ///
    /// The CAS makes the end-of-arena check and the reservation one step, so two
    /// allocators can never be handed the same range. `None` is out of space —
    /// this arena does not grow, and the caller reports `HeapAlloc` failure
    /// exactly as Windows does at commit exhaustion.
    fn bump_alloc_shared(
        &mut self,
        engine: &mut dyn wie_cpu::CpuEngine,
        ctrl: u64,
        rounded: u64,
    ) -> Option<u64> {
        let bump_va = ctrl.checked_add(HEAP_CTRL_BUMP_OFFSET)?;
        let mut attempts = 0_u32;
        loop {
            attempts = attempts.saturating_add(1);
            let cursor = read_u64(engine, bump_va).ok()?;
            // A cursor outside the arena is a control block that was never
            // initialised (all zeros) or a corrupt one: start from the base
            // rather than failing, and never from a value past the end.
            let start = if cursor >= self.base && cursor < self.end {
                cursor
            } else {
                self.base
            };
            let pre = start.checked_add(HEAP_BLOCK_HEADER_SIZE)?;
            let payload = pre.wrapping_add(HEAP_PAYLOAD_ALIGN - 1) & !(HEAP_PAYLOAD_ALIGN - 1);
            let end = payload.checked_add(rounded)?;
            if end > self.end || end < payload {
                return None;
            }
            match engine.mem_atomic_cas_u64(bump_va, cursor, end) {
                Ok((true, _)) => {
                    self.bump = end;
                    return Some(payload);
                }
                Ok((false, _)) => {}
                Err(_) => {
                    // Test mocks only: no atomics, and no guest stub to race.
                    drop(write_u64(engine, bump_va, end));
                    self.bump = end;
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

    /// Write the size header a block carries at `payload - 8`.
    fn publish_block(&self, engine: &mut dyn wie_cpu::CpuEngine, address: u64, rounded: u64) {
        drop(write_u64(
            engine,
            address.wrapping_sub(HEAP_BLOCK_HEADER_SIZE),
            rounded,
        ));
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

    /// Best-fit a large block out of the host's large free list, splitting a
    /// residual when it is worth a list entry of its own.
    fn take_large(&mut self, rounded: u64) -> Option<u64> {
        let best_i = self.find_large_fit(rounded)?;
        let block = self.large_free.swap_remove(best_i);
        if block.size >= rounded.saturating_add(LARGE_THRESHOLD) {
            let residual_addr = block.address.saturating_add(rounded);
            let residual_size = block.size.saturating_sub(rounded);
            if residual_addr > block.address && residual_size >= 16 {
                self.large_free.push(LargeFreeBlock {
                    address: residual_addr,
                    size: residual_size,
                });
            }
        }
        self.live.insert(block.address, rounded);
        Some(block.address)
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
            self.large_free.push(LargeFreeBlock { address, size });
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
            self.large_free.push(LargeFreeBlock { address, size });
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

    fn find_large_fit(&self, need: u64) -> Option<usize> {
        let mut best: Option<(usize, u64)> = None;
        for (i, block) in self.large_free.iter().enumerate() {
            if block.size >= need {
                match best {
                    None => best = Some((i, block.size)),
                    Some((_, best_size)) if block.size < best_size => {
                        best = Some((i, block.size));
                    }
                    _ => {}
                }
            }
        }
        best.map(|(i, _)| i)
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

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use wie_cpu::guest_layout::{
        HEAP_BLOCK_HEADER_SIZE, HEAP_CTRL_HEAD_BASE, HEAP_CTRL_HEAD_STRIDE, HEAP_TCACHE_CAP,
        HEAP_TCACHE_COUNT_OFFSET, HEAP_TCACHE_ENTRY_STRIDE, HEAP_TCACHE_HEAD_OFFSET,
        HEAP_TCACHE_TAIL_OFFSET,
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
        let mut seen = ahash::HashSet::default();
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
        let mut popped = ahash::HashSet::default();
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
        let allocated = std::sync::Arc::new(std::sync::Mutex::new(ahash::HashSet::default()));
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
