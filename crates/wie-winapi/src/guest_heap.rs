//! Guest process-heap: segregated free-list (size classes) + bump for virgin space.
//!
//! Goals:
//! - **Correct free**: blocks return to freelists and are reused (no permanent arena leak).
//! - **Fast path O(1)**: alloc/free for class-sized blocks are stack pop/push + HashMap.
//! - Large blocks use a separate free list with best-fit scan (rare for WIE).

use ahash::HashMap;
use ahash::HashMapExt;
use wie_cpu::guest_layout::{
    HEAP_BLOCK_HEADER_SIZE, HEAP_CTRL_BUMP_OFFSET, HEAP_CTRL_HEAD_BASE, HEAP_CTRL_HEAD_STRIDE,
    HEAP_PAYLOAD_ALIGN,
};

use crate::guest_memory::{read_u64, write_u64};

/// Size-class ladder + large threshold, shared by every consumer of the guest
/// heap layout. Single home: [`wie_cpu::guest_layout`].
pub use wie_cpu::guest_layout::{
    HEAP_CTRL_LOCK_OFFSET, HEAP_CTRL_LOCK_SIZE, HEAP_SIZE_CLASS_COUNT, LARGE_THRESHOLD,
    SIZE_CLASSES,
};

/// How many turns a host thread spins for the guest heap lock before yielding.
///
/// The holder is always another guest thread inside the in-guest `HeapAlloc`/
/// `HeapFree` stub, which holds the word for a handful of instructions, so the
/// spin is short. A yield after a bounded spin is what keeps a descheduled
/// holder from burning a core for a whole timeslice.
const HEAP_LOCK_SPINS: u32 = 64;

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
    /// Bump cursor for never-before-used space (always ≥ `base`, ≤ `end`).
    bump: u64,
    /// Free lists for each size class (LIFO stacks of block addresses).
    free_lists: [Vec<u64>; HEAP_SIZE_CLASS_COUNT],
    /// Free large blocks (size > [`LARGE_THRESHOLD`]).
    large_free: Vec<LargeFreeBlock>,
    /// Live allocations: payload address → allocated size (class or large rounded).
    live: HashMap<u64, u64>,
    /// When set, freelist heads + bump live in guest memory at this VA (shared with
    /// in-guest HeapAlloc/HeapFree helpers). Host path must use
    /// [`Self::sync_from_guest`] / [`Self::sync_to_guest`].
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

    /// Attach shared guest control block (bump + freelist heads).
    pub fn attach_guest_control(&mut self, ctrl_va: u64) {
        self.guest_ctrl_va = Some(ctrl_va);
    }

    fn head_va(ctrl: u64, class: usize) -> u64 {
        let class_u64 = u64::try_from(class).unwrap_or(0);
        ctrl.wrapping_add(HEAP_CTRL_HEAD_BASE)
            .wrapping_add(class_u64.wrapping_mul(HEAP_CTRL_HEAD_STRIDE))
    }

    /// Pull only the bump cursor (O(1)). Freelists stay in guest memory.
    pub fn sync_bump_from_guest(&mut self, engine: &mut dyn wie_cpu::CpuEngine) {
        let Some(ctrl) = self.guest_ctrl_va else {
            return;
        };
        if let Ok(bump) = read_u64(engine, ctrl.wrapping_add(HEAP_CTRL_BUMP_OFFSET)) {
            self.bump = bump;
        }
    }

    pub fn sync_bump_to_guest(&self, engine: &mut dyn wie_cpu::CpuEngine) {
        let Some(ctrl) = self.guest_ctrl_va else {
            return;
        };
        drop(write_u64(
            engine,
            ctrl.wrapping_add(HEAP_CTRL_BUMP_OFFSET),
            self.bump,
        ));
    }

    /// High-water mark used by GDI handle generators (not a free cursor).
    #[must_use]
    pub fn bump_cursor(&self) -> u64 {
        self.bump
    }

    /// Number of live allocations (debug / handle serial helpers).
    #[must_use]
    pub fn live_count(&self) -> usize {
        self.live.len()
    }

    /// Allocates `size` bytes (16-byte aligned). Returns 0 on OOM.
    ///
    /// When guest control is attached, call [`Self::sync_from_guest`] before and
    /// [`Self::sync_to_guest`] after (handlers that also write size headers).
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
            // Large: best-fit among free large blocks, else bump.
            if let Some(best_i) = self.find_large_fit(rounded) {
                let block = self.large_free.swap_remove(best_i);
                // Optional: residual remainder goes back to freelist if large enough.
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
                return (block.address, false);
            }
            (self.bump_alloc(rounded), true)
        }
    }

    /// Like [`Self::alloc`], but keeps guest control block + size headers coherent.
    ///
    /// **O(1)** against guest freelist heads — never walks the free chain (wall-clock).
    pub fn alloc_coherent(&mut self, engine: &mut dyn wie_cpu::CpuEngine, size: u64) -> u64 {
        self.alloc_coherent_virgin(engine, size).0
    }

    /// Like [`Self::alloc_coherent`], and also reports whether the block came
    /// from virgin bump space — see [`Self::alloc_virgin`].
    ///
    /// Every read and write of the guest control block happens with the guest
    /// heap lock held, because the in-guest `HeapAlloc` stub pops the same
    /// freelist heads: see [`Self::with_guest_lock`]. An allocation the host
    /// cannot take the lock for is refused rather than served from the host's
    /// own bump cursor, which the guest does not know about — a block handed
    /// out of the host cursor while the guest cursor stands still is the same
    /// double handout this lock exists to stop.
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

        if rounded <= LARGE_THRESHOLD {
            let class = size_class_index(rounded);
            let Some((addr, virgin)) = self.with_guest_lock(engine, ctrl, |heap, engine| {
                let header_va = Self::head_va(ctrl, class);
                if let Some(head) = read_u64(engine, header_va).ok()
                    && head != 0
                    && head >= heap.base
                    && head < heap.end
                {
                    let next = read_u64(engine, head).unwrap_or(0);
                    drop(write_u64(engine, header_va, next));
                    drop(write_u64(
                        engine,
                        head.wrapping_sub(HEAP_BLOCK_HEADER_SIZE),
                        rounded,
                    ));
                    return (head, false);
                }
                // Bump from guest cursor.
                heap.sync_bump_from_guest(engine);
                let addr = heap.bump_alloc(rounded);
                if addr != 0 {
                    drop(write_u64(
                        engine,
                        addr.wrapping_sub(HEAP_BLOCK_HEADER_SIZE),
                        rounded,
                    ));
                    heap.sync_bump_to_guest(engine);
                }
                (addr, true)
            }) else {
                tracing::warn!("guest heap lock unavailable: HeapAlloc refused");
                return (0, false);
            };
            if addr != 0 {
                self.live.insert(addr, rounded);
            }
            return (addr, virgin);
        }

        // Large: host large freelist + guest bump only.
        let Some((addr, virgin)) = self.with_guest_lock(engine, ctrl, |heap, engine| {
            heap.sync_bump_from_guest(engine);
            let (addr, virgin) = heap.alloc_virgin(size);
            if addr != 0 {
                if let Some(sz) = heap.live.get(&addr).copied() {
                    drop(write_u64(
                        engine,
                        addr.wrapping_sub(HEAP_BLOCK_HEADER_SIZE),
                        sz,
                    ));
                }
                heap.sync_bump_to_guest(engine);
            }
            (addr, virgin)
        }) else {
            tracing::warn!("guest heap lock unavailable: HeapAlloc refused");
            return (0, false);
        };
        (addr, virgin)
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

    /// Free that also accepts guest-allocated blocks (size from header).
    /// **O(1)** guest head push — no freelist rebuild.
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
    /// Push a block onto its size class's guest freelist, or onto the host's
    /// large list.
    ///
    /// The push is a read-modify-write of the class head, so it runs under the
    /// guest heap lock for the same reason the pop does: the in-guest
    /// `HeapFree` stub pushes onto that head too, and a lost update loses a
    /// whole block from the free list or, worse, makes two blocks share one
    /// link.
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
        if size > LARGE_THRESHOLD {
            self.large_free.push(LargeFreeBlock { address, size });
        } else {
            let class = size_class_index(size);
            if self
                .with_guest_lock(engine, ctrl, |_, engine| {
                    let header_va = Self::head_va(ctrl, class);
                    let old_head = read_u64(engine, header_va).unwrap_or(0);
                    drop(write_u64(engine, address, old_head));
                    drop(write_u64(engine, header_va, address));
                })
                .is_none()
            {
                // Nothing was pushed, so the block stays live for the caller's
                // retry instead of going missing from both lists.
                tracing::warn!("guest heap lock unavailable: HeapFree refused");
                return false;
            }
        }
        drop(write_u64(
            engine,
            address.wrapping_sub(HEAP_BLOCK_HEADER_SIZE),
            0,
        ));
        true
    }

    /// Run `body` with the guest heap lock held, or `None` if it could not be
    /// taken.
    ///
    /// The control block is the heap's only free list and two threads on two
    /// sides mutate it: guest threads inside the in-guest `HeapAlloc`/
    /// `HeapFree` stubs (`with a locked `xchg`), and host threads in the
    /// handlers below. Without the lock a host pop that interleaves a guest pop
    /// returns the same block to both, and the second owner's bytes land in the
    /// first one's live object — the failure looks like a random corrupted
    /// pointer a few milliseconds later, at whatever code owns the block.
    ///
    /// `None` means the control page is not mappable (a session tearing down),
    /// and every caller treats that as "do not touch guest heap state".
    fn with_guest_lock<R>(
        &mut self,
        engine: &mut dyn wie_cpu::CpuEngine,
        ctrl: u64,
        body: impl FnOnce(&mut Self, &mut dyn wie_cpu::CpuEngine) -> R,
    ) -> Option<R> {
        if !heap_lock_acquire(engine, ctrl) {
            return None;
        }
        let out = body(self, engine);
        heap_lock_release(engine, ctrl);
        Some(out)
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

/// Take the guest heap lock; `false` when the engine cannot reach the word.
///
/// The in-guest stubs hold this word with a locked `xchg` on guest memory, and
/// the engine's exchange is an atomic on the same bytes, so the two serialise
/// exactly as two guest threads do. What must never happen is a plain
/// read-modify-write of the freelist heads on this side: the control block is
/// the heap's only free list, so a lost update hands one block to two owners.
///
/// Spins first (the holder is another guest thread a few instructions into its
/// stub) and yields after [`HEAP_LOCK_SPINS`], so a holder descheduled for a
/// timeslice does not cost a full core here.
fn heap_lock_acquire(engine: &mut dyn wie_cpu::CpuEngine, ctrl: u64) -> bool {
    let Some(lock_va) = ctrl.checked_add(HEAP_CTRL_LOCK_OFFSET) else {
        return false;
    };
    let mut spins = 0_u32;
    loop {
        match engine.mem_atomic_swap_u32(lock_va, 1) {
            Ok(0) => return true,
            Ok(_) => {}
            Err(_) => return false,
        }
        if spins < HEAP_LOCK_SPINS {
            spins = spins.saturating_add(1);
            std::hint::spin_loop();
        } else {
            std::thread::yield_now();
        }
    }
}

/// Release the guest heap lock; a failure leaves the holder's worth of state
/// intact and is reported rather than ignored by the caller's own result.
fn heap_lock_release(engine: &mut dyn wie_cpu::CpuEngine, ctrl: u64) {
    let Some(lock_va) = ctrl.checked_add(HEAP_CTRL_LOCK_OFFSET) else {
        return;
    };
    if engine.mem_atomic_swap_u32(lock_va, 0).is_err() {
        tracing::warn!("guest heap lock could not be released");
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use wie_cpu::CpuEngine;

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

    /// A guest heap over one 64 KiB arena plus a control page, with a shared
    /// control block attached, and one class-sized block sitting on the free
    /// list so a pop has something to take.
    ///
    /// Returns the engine, the heap and the block that is free on the list. The
    /// block is freed through the coherent path on purpose: that is what puts
    /// it on the *guest* head the in-guest stub also pops.
    fn primed_heap() -> (wie_cpu::IcedCpu, GuestHeap, u64) {
        const HEAP_BASE: u64 = 0x1000_0000;
        const HEAP_SIZE: usize = 0x1_0000;
        const CTRL_BASE: u64 = 0x1002_0000;
        let mut engine = wie_cpu::IcedCpu::open_x86_64();
        engine
            .mem_map(HEAP_BASE, HEAP_SIZE, wie_cpu::RwxPerms::READ_WRITE)
            .expect("map heap arena");
        engine
            .mem_map(CTRL_BASE, 0x1000, wie_cpu::RwxPerms::READ_WRITE)
            .expect("map control page");
        let mut ctrl = vec![0_u8; HEAP_CTRL_LOCK_OFFSET as usize + 8];
        ctrl[..8].copy_from_slice(&HEAP_BASE.to_le_bytes());
        engine
            .mem_write(CTRL_BASE, &ctrl)
            .expect("seed control block");
        let mut heap = GuestHeap::new(HEAP_BASE, HEAP_BASE + HEAP_SIZE as u64);
        heap.attach_guest_control(CTRL_BASE);
        let block = heap.alloc_coherent(&mut engine, 32);
        assert_ne!(block, 0, "priming allocation");
        assert!(heap.free_coherent(&mut engine, block), "prime free list");
        (engine, heap, block)
    }

    fn head_of(engine: &mut wie_cpu::IcedCpu, ctrl: u64, size: u64) -> u64 {
        let class = size_class_index(size);
        read_u64(engine, GuestHeap::head_va(ctrl, class)).expect("read class head")
    }

    fn lock_word(engine: &mut wie_cpu::IcedCpu, ctrl: u64) -> u32 {
        let mut bytes = [0_u8; 4];
        engine
            .mem_read(ctrl + HEAP_CTRL_LOCK_OFFSET, &mut bytes)
            .expect("read lock word");
        u32::from_le_bytes(bytes)
    }

    fn set_lock_word(engine: &mut wie_cpu::IcedCpu, ctrl: u64, value: u32) {
        engine
            .mem_write(ctrl + HEAP_CTRL_LOCK_OFFSET, &value.to_le_bytes())
            .expect("write lock word");
    }

    /// The regression this lock exists for: a host pop that interleaves a guest
    /// pop hands the same block to two owners, and the second owner's bytes land
    /// in the first owner's live object.
    ///
    /// The guest side is simulated the way the stub holds it — the lock word set
    /// — so the assertion is exactly the interleaving that cannot be allowed: the
    /// host allocation must not take the free block while another thread holds
    /// the word, and must take it once the word is released.
    #[test]
    fn a_host_allocation_waits_for_the_guest_heap_lock() {
        const CTRL: u64 = 0x1002_0000;
        let (engine, heap, free_block) = primed_heap();
        let mut guest_engine = wie_cpu::IcedCpu::new_shared(&engine);
        assert_eq!(head_of(&mut guest_engine, CTRL, 32), free_block);

        // Another thread holds the lock, exactly as an in-guest stub does
        // between its pop and its release.
        set_lock_word(&mut guest_engine, CTRL, 1);

        let (tx, rx) = std::sync::mpsc::channel();
        let worker_mem = wie_cpu::IcedCpu::new_shared(&engine);
        let mut worker_heap = heap.clone();
        let worker = std::thread::spawn(move || {
            let mut engine = worker_mem;
            let block = worker_heap.alloc_coherent(&mut engine, 32);
            let _ = tx.send(block);
        });

        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(200))
                .is_err(),
            "the host allocation took the free list while the guest heap lock was held"
        );
        // The head is untouched: still the free block, still one owner.
        assert_eq!(head_of(&mut guest_engine, CTRL, 32), free_block);

        set_lock_word(&mut guest_engine, CTRL, 0);
        let allocated = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the host allocation completes once the lock is released");
        assert_eq!(
            allocated, free_block,
            "after the release the freed block is what the host pops"
        );
        // The lock is not left held: the next guest stub would spin forever.
        assert_eq!(lock_word(&mut guest_engine, CTRL), 0);
        assert_eq!(
            head_of(&mut guest_engine, CTRL, 32),
            0,
            "the popped block is off the list"
        );
        worker.join().expect("worker thread");
    }

    /// A host free waits for the same word: its push is a read-modify-write of
    /// the class head, so racing a guest push can strand a block or make two
    /// blocks share one link.
    #[test]
    fn a_host_free_waits_for_the_guest_heap_lock() {
        const CTRL: u64 = 0x1002_0000;
        let (engine, heap, free_block) = primed_heap();
        let mut guest_engine = wie_cpu::IcedCpu::new_shared(&engine);
        let mut other_heap = heap.clone();
        // Drain the class so the assertion below can tell "untouched" from
        // "pushed", then bump a second, distinct block to be the one freed.
        let (popped, live_block) = {
            let mut engine = wie_cpu::IcedCpu::new_shared(&engine);
            let popped = other_heap.alloc_coherent(&mut engine, 32);
            let live = other_heap.alloc_coherent(&mut engine, 32);
            (popped, live)
        };
        assert_eq!(popped, free_block, "the primed free block is what pops");
        assert_ne!(live_block, 0);
        assert_ne!(live_block, free_block);
        assert_eq!(head_of(&mut guest_engine, CTRL, 32), 0, "class drained");

        set_lock_word(&mut guest_engine, CTRL, 1);
        let (tx, rx) = std::sync::mpsc::channel();
        let worker_mem = wie_cpu::IcedCpu::new_shared(&engine);
        let mut worker_heap = heap.clone();
        let worker = std::thread::spawn(move || {
            let mut engine = worker_mem;
            let freed = worker_heap.free_coherent(&mut engine, live_block);
            let _ = tx.send(freed);
        });
        assert!(
            rx.recv_timeout(std::time::Duration::from_millis(200))
                .is_err(),
            "the host free pushed past the guest heap lock"
        );
        assert_eq!(
            head_of(&mut guest_engine, CTRL, 32),
            0,
            "the class head is untouched while the lock is held"
        );

        set_lock_word(&mut guest_engine, CTRL, 0);
        let freed = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the host free completes once the lock is released");
        assert!(freed, "the block was live, so the free reports success");
        assert_eq!(
            head_of(&mut guest_engine, CTRL, 32),
            live_block,
            "the freed block is the new class head"
        );
        assert_eq!(lock_word(&mut guest_engine, CTRL), 0);
        worker.join().expect("worker thread");
    }
}
