//! GuestMemory byte I/O + soft-translate page walk: `read` / `write` / `fetch_into`,
//! bulk `host_span` / `mem_copy` / `mem_fill`, and the TLB entry helpers
//! (`page_tlb_entry` / `page_data_ptr` / `page_protect_meta`).

use super::{
    GuestMemBackend, PAGE_SIZE, PAGE_SIZE_USIZE, PageProtectMeta, PageState, PageTlbEntry, backend,
    protect,
};
use crate::CpuError;

/// Attempts a data access may make when the *map moved under it*.
///
/// A generation bump is global: it says "someone, somewhere, mapped, protected or
/// freed something", not "the page you are touching is wrong". During a churn
/// workload every thread's access can therefore land inside another thread's bump
/// window, and reporting that as a guest fault kills a thread that did nothing
/// wrong. The retry is bounded and always re-checks the access against the page
/// map, which is the authority: if the page is gone or now denies the access, the
/// retry terminates in a fault on its first iteration.
///
/// **Why 64 and not 3.** At 3, a continuous churn (one thread freeing and
/// re-allocating another region in a tight loop) exhausted the bound on its own:
/// measured **1 of 200 000 accesses**, ~5e-6, in the churn sensor
/// (`mem::tests::a_peer_churn_of_another_region_never_faults_a_stable_access`),
/// which showed up as a red release-suite run roughly every 6-8 suites. Each
/// attempt already yields to the mapping thread, so the bound is not a
/// responsiveness control — it is the line between "the map was busy" and "the map
/// is pathological". A retry costs a page-map lookup plus a yield, and only an
/// access that lands in a bump window reaches it at all, so 64 of them is still a
/// sub-millisecond worst case on a path that is already the slow one. Exhaustion
/// still reports the count, so a churn that never settles is a named fault rather
/// than a silent success — which is the property the bound exists to protect.
const DATA_ACCESS_ATTEMPTS: u32 = 64;

/// Why a single data-access attempt did not complete.
enum DataAccess {
    /// The page map says this access is illegal — a guest fault, never retried.
    Fault(CpuError),
    /// The map moved under the attempt; the page may still permit exactly this
    /// access, so re-resolve and check again.
    Retry,
}

impl super::GuestMemory {
    /// Write `bytes` at guest `address` after SPC (write permission).
    ///
    /// Uses pointer-based write to mmap arena data plane — no backend mutation,
    /// so this method takes `&self` and is safe for concurrent caller threads.
    ///
    /// A generation bump that lands between the page check and the store is
    /// re-resolved and re-checked rather than reported (see [`DataAccess`]); a
    /// page that is genuinely gone or read-only still fails on the first attempt.
    pub(crate) fn write(&self, address: u64, bytes: &[u8]) -> Result<(), crate::CpuError> {
        self.data_access("mem_write", address, || self.write_attempt(address, bytes))
    }

    /// One write attempt; see [`Self::write`].
    fn write_attempt(&self, address: u64, bytes: &[u8]) -> Result<(), DataAccess> {
        let gen_start = self.generation();
        self.pages
            .check_access(address, bytes.len(), protect::AccessKind::Write)
            .map_err(DataAccess::Fault)?;
        // Lock-free pointer-based write: each page is resolved separately
        // since cross-page spans may cross arena boundaries.
        let mut offset = 0_usize;
        let mut va = address;
        while offset < bytes.len() {
            let page_off = usize::try_from(va & (PAGE_SIZE - 1))
                .map_err(|_| CpuError::Message("page offset does not fit usize".into()))
                .map_err(DataAccess::Fault)?;
            let src = bytes
                .get(offset..)
                .ok_or_else(|| CpuError::Message("write slice OOB".into()))
                .map_err(DataAccess::Fault)?;
            let room_in_page = PAGE_SIZE_USIZE.saturating_sub(page_off);
            let chunk = room_in_page.min(src.len());
            let dst = self.backend.write_ptr(va);
            // A null resolve is only a fault if the map has *not* moved: under a
            // concurrent release the arena array can be mid-rebuild, which is the
            // same "lost race reported as a fault" shape as the generation check.
            let Some(dst) = dst else {
                return Err(if self.generation() == gen_start {
                    DataAccess::Fault(CpuError::Message(format!("mem_write unmapped {va:#x}")))
                } else {
                    DataAccess::Retry
                });
            };
            // Generation check BEFORE the write guards against concurrent arena
            // removal (VirtualFree/MEM_RELEASE unmaps the arena and bumps the
            // generation), so this never stores through a freed host pointer.
            if self.generation() != gen_start {
                return Err(DataAccess::Retry);
            }
            #[expect(unsafe_code)]
            unsafe {
                std::ptr::copy_nonoverlapping(src.as_ptr(), dst, chunk);
            }
            offset = offset.saturating_add(chunk);
            va = va.saturating_add(u64::try_from(chunk).unwrap_or(0));
        }
        Ok(())
    }

    /// Read into `bytes` from guest `address` after SPC (read permission).
    ///
    /// Same re-resolve contract as [`Self::write`].
    pub(crate) fn read(&self, address: u64, bytes: &mut [u8]) -> Result<(), crate::CpuError> {
        self.data_access("mem_read", address, || self.read_attempt(address, bytes))
    }

    /// One read attempt; see [`Self::read`].
    fn read_attempt(&self, address: u64, bytes: &mut [u8]) -> Result<(), DataAccess> {
        let gen_start = self.generation();
        self.pages
            .check_access(address, bytes.len(), protect::AccessKind::Read)
            .map_err(DataAccess::Fault)?;
        // Generation check BEFORE the read guards against concurrent arena removal
        // by another thread (VirtualFree/MEM_RELEASE bumps generation + unmap).
        if self.generation() != gen_start {
            return Err(DataAccess::Retry);
        }
        self.backend.read(address, bytes).map_err(|e| {
            if self.generation() == gen_start {
                DataAccess::Fault(e)
            } else {
                DataAccess::Retry
            }
        })
    }

    /// Bounded re-resolve loop shared by [`Self::read`], [`Self::write`] and
    /// [`Self::fetch_into`].
    ///
    /// Each turn re-runs `check_access`, so the page map — not the retry — decides
    /// whether the access is legal. On exhaustion the last attempt's own error is
    /// reported, and a churn that never settles is a fault with the reason spelled
    /// out: never a silent success.
    fn data_access<T, F>(&self, op: &str, address: u64, mut attempt: F) -> Result<T, CpuError>
    where
        F: FnMut() -> Result<T, DataAccess>,
    {
        let mut attempts = 0_u32;
        loop {
            attempts = attempts.saturating_add(1);
            match attempt() {
                Ok(value) => return Ok(value),
                Err(DataAccess::Fault(e)) => return Err(e),
                Err(DataAccess::Retry) => {
                    if attempts >= DATA_ACCESS_ATTEMPTS {
                        // The map kept moving. Deliberately *not* a success: report
                        // it, with the count, so a churn that never settles shows up
                        // as a fault instead of vanishing.
                        return Err(CpuError::Message(format!(
                            "{op} generation changed at {address:#x} \
                             (concurrent map/free, {attempts} attempts)"
                        )));
                    }
                    // Give the mapping thread a chance to leave its critical
                    // section before re-resolving. Slow path only.
                    std::thread::yield_now();
                }
            }
        }
    }

    /// Copy `len` bytes guest→guest without bouncing through a host buffer.
    ///
    /// Uses `memmove` semantics, so overlapping ranges are well defined — which
    /// is what `memmove` needs and what `memcpy` callers get for free. Returns
    /// `false` when either side is not a single mapped span with the required
    /// permission, leaving the caller to fall back to read+write.
    pub(crate) fn mem_copy(&self, dst: u64, src: u64, len: usize) -> bool {
        if len == 0 {
            return true;
        }
        let (Some(s), Some(d)) = (
            self.host_span(src, len, false),
            self.host_span(dst, len, true),
        ) else {
            return false;
        };
        // SAFETY: both spans validated for `len` bytes with the needed
        // permission; `copy` (memmove) is defined for overlapping ranges.
        #[expect(unsafe_code)]
        unsafe {
            std::ptr::copy(s, d, len);
        }
        true
    }

    /// Fill `len` guest bytes with `byte`. Returns `false` if not mappable.
    pub(crate) fn mem_fill(&self, address: u64, byte: u8, len: usize) -> bool {
        if len == 0 {
            return true;
        }
        let Some(d) = self.host_span(address, len, true) else {
            return false;
        };
        // SAFETY: span validated writable for `len` bytes.
        #[expect(unsafe_code)]
        unsafe {
            std::ptr::write_bytes(d, byte, len);
        }
        true
    }

    /// Soft-translate a **contiguous** guest range to a host pointer for bulk copy.
    ///
    /// Used by REP MOVS/STOS after SPC. Never returns guest VAs.
    ///
    /// `None` means **"no fast pointer", not "not writable"**: this is a
    /// capability query, and the caller must fall back to [`Self::write`], which
    /// is the permission authority. Two independent reasons produce `None`:
    /// the protection denies the access (the write would fail anyway), or the
    /// span is executable (a raw store would bypass the code-invalidation drain,
    /// see `PageProtect::allows_soft_store`) — and in that second case
    /// `Self::write` *succeeds*.
    ///
    /// Returns `None` when:
    /// - `len == 0` or the range wraps,
    /// - SPC denies the access for the whole span,
    /// - multi-page range is not entirely inside one mmap arena,
    /// - single-page host resolve fails (uncommitted / NOACCESS).
    ///
    /// On success, the returned pointer is valid for `len` bytes for the lifetime
    /// of this `GuestMemory` borrow (and until the covering arena is released).
    #[must_use]
    pub(crate) fn host_span(&self, address: u64, len: usize, write: bool) -> Option<*mut u8> {
        if len == 0 {
            return None;
        }
        let gen_start = self.generation();
        let len_u = u64::try_from(len).ok()?;
        let end = address.checked_add(len_u)?;
        let kind = if write {
            protect::AccessKind::Write
        } else {
            protect::AccessKind::Read
        };
        self.pages.check_access(address, len, kind).ok()?;

        // Never host-span *write* onto executable pages (SMC must
        // go through `write` + code-invalidate). Reads of RX code are fine.
        if write && self.range_allows_execute(address, len) {
            return None;
        }

        let page_off = usize::try_from(address & (backend::PAGE_SIZE - 1)).ok()?;
        // Single-page: resolve via page walk.
        if page_off.saturating_add(len) <= backend::PAGE_SIZE_USIZE {
            let entry = self.page_tlb_entry_walk(address >> backend::PAGE_SHIFT)?;
            if write && !entry.allow_w {
                return None;
            }
            if !write && !entry.allow_r {
                return None;
            }
            // Generation check: ensure arena is still alive before returning pointer.
            if self.generation() != gen_start {
                return None;
            }
            // SAFETY: host is a mapped page base; in-page offset + len checked.
            #[expect(unsafe_code)]
            return Some(unsafe { entry.host.add(page_off) });
        }

        // Multi-page: require one contiguous mmap arena covering [address, end).
        let guest_base = self.backend.arena_guest_base_for_va(address)?;
        let guest_base_last = self
            .backend
            .arena_guest_base_for_va(end.saturating_sub(1))?;
        if guest_base != guest_base_last {
            return None;
        }
        let host_base = self.backend.arena_host_base_for_va(address)?;
        if host_base == 0 {
            return None;
        }
        let arena_offset = address.checked_sub(guest_base)?;
        let arena_offset_usize = usize::try_from(arena_offset).ok()?;
        if self.generation() != gen_start {
            return None;
        }
        // SAFETY: SPC passed; start and last byte share one arena; soft translate.
        #[expect(unsafe_code)] // host base address → data pointer
        Some(unsafe { (host_base as *mut u8).add(arena_offset_usize) })
    }

    /// Atomic 32-bit swap on a guest word; the host half of a lock guest code
    /// also holds (`CpuEngine::mem_atomic_swap_u32`).
    ///
    /// The arena's host pages are the guest's pages, so this RMW is in the same
    /// coherency domain as the guest's own locked `xchg`: an exchange here and
    /// an exchange there serialise, which a read followed by a write would not.
    ///
    /// # Errors
    /// The word is misaligned, or [`Self::host_span`] refuses the span
    /// (unmapped, not writable, or executable — a host store into guest code is
    /// the one write that must go through `write` and its invalidation).
    pub(crate) fn atomic_swap_u32(&self, address: u64, value: u32) -> Result<u32, crate::CpuError> {
        const WORD: usize = 4;
        if !address.is_multiple_of(WORD as u64) {
            return Err(crate::CpuError::Message(format!(
                "atomic guest access at {address:#x} is not 4-byte aligned"
            )));
        }
        let ptr = self.host_span(address, WORD, true).ok_or_else(|| {
            crate::CpuError::Message(format!(
                "atomic guest access at {address:#x} has no writable host span"
            ))
        })?;
        // SAFETY: `host_span` checked the alignment above and the software
        // permission, and returns a pointer valid for four bytes in a live
        // arena; every access through it is this atomic exchange, which is what
        // makes it one lock with the guest's own `xchg`.
        #[expect(unsafe_code)]
        let previous = unsafe {
            (*ptr.cast::<std::sync::atomic::AtomicU32>())
                .swap(value, std::sync::atomic::Ordering::SeqCst)
        };
        Ok(previous)
    }

    /// Atomic 64-bit compare-and-swap on a guest word (the host half of a
    /// lock-free loop guest code also runs).
    ///
    /// Same coherency argument as [`Self::atomic_swap_u32`]: the arena's host
    /// pages *are* the guest's pages, so this exchange and a guest `lock
    /// cmpxchg` on the same word serialise. It exists for a cell whose new
    /// value depends on its old one and whose update must not be torn — the
    /// process heap's bump cursor, where a plain read-then-write would hand the
    /// same bytes to two allocators.
    ///
    /// # Errors
    /// The word is misaligned, or [`Self::host_span`] refuses the span
    /// (unmapped, not writable, or executable).
    pub(crate) fn atomic_cas_u64(
        &self,
        address: u64,
        expected: u64,
        new: u64,
    ) -> Result<(bool, u64), crate::CpuError> {
        const WORD: usize = 8;
        if !address.is_multiple_of(WORD as u64) {
            return Err(crate::CpuError::Message(format!(
                "atomic guest access at {address:#x} is not 8-byte aligned"
            )));
        }
        let ptr = self.host_span(address, WORD, true).ok_or_else(|| {
            crate::CpuError::Message(format!(
                "atomic guest access at {address:#x} has no writable host span"
            ))
        })?;
        // SAFETY: `host_span` checked the alignment above and the software
        // permission, and returns a pointer valid for eight bytes in a live
        // arena; the atomic read-modify-write is what makes it one operation
        // with the guest's own locked compare-and-swap.
        #[expect(unsafe_code)]
        let previous = unsafe {
            (*ptr.cast::<std::sync::atomic::AtomicU64>()).compare_exchange(
                expected,
                new,
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
            )
        };
        match previous {
            Ok(seen) => Ok((true, seen)),
            Err(seen) => Ok((false, seen)),
        }
    }

    /// Run the native atomic `op` on the 4-byte guest cell at `address` and
    /// return what it returns.
    ///
    /// For a host read-modify-write racing guest `lock` instructions on the
    /// same word: `fetch_add` and friends are single host atomics, where a
    /// compare-and-swap retry loop keeps losing to a vCPU that rewrites the
    /// word every few nanoseconds.
    pub(crate) fn atomic_with_i32(
        &self,
        address: u64,
        op: &mut dyn FnMut(&std::sync::atomic::AtomicI32) -> i32,
    ) -> Result<i32, crate::CpuError> {
        let ptr = self.atomic_cell(address, 4)?;
        // SAFETY: `atomic_cell` checked alignment and the software permission
        // and returns a pointer valid for four bytes while `self` is borrowed.
        #[expect(unsafe_code)]
        let cell = unsafe { &*ptr.cast::<std::sync::atomic::AtomicI32>() };
        Ok(op(cell))
    }

    /// The 8-byte twin of [`Self::atomic_with_i32`].
    pub(crate) fn atomic_with_i64(
        &self,
        address: u64,
        op: &mut dyn FnMut(&std::sync::atomic::AtomicI64) -> i64,
    ) -> Result<i64, crate::CpuError> {
        let ptr = self.atomic_cell(address, 8)?;
        // SAFETY: as in `atomic_with_i32`, for eight bytes.
        #[expect(unsafe_code)]
        let cell = unsafe { &*ptr.cast::<std::sync::atomic::AtomicI64>() };
        Ok(op(cell))
    }

    /// The writable, `width`-aligned host pointer behind a guest atomic cell.
    fn atomic_cell(&self, address: u64, width: usize) -> Result<*mut u8, crate::CpuError> {
        if !address.is_multiple_of(width as u64) {
            return Err(crate::CpuError::Message(format!(
                "atomic guest access at {address:#x} is not {width}-byte aligned"
            )));
        }
        self.host_span(address, width, true).ok_or_else(|| {
            crate::CpuError::Message(format!(
                "atomic guest access at {address:#x} has no writable host span"
            ))
        })
    }

    /// Atomic 128-bit compare-and-swap on a guest cell, as `u128`: returns
    /// `(swapped, previous)`.
    ///
    /// The 16-byte twin of [`Self::atomic_cas_u64`], and it shares the
    /// interpreter's implementation
    /// ([`crate::exec::cas128::host_guest_cas128`]) rather than duplicating it,
    /// so a host CAS on a cell is the same operation a guest `lock cmpxchg16b`
    /// performs on it.
    ///
    /// # Errors
    /// The cell is not 16-byte aligned, or the operand is not a writable mapped
    /// span of guest memory.
    pub(crate) fn atomic_cas_u128(
        &self,
        address: u64,
        expected: u128,
        new: u128,
    ) -> Result<(bool, u128), crate::CpuError> {
        crate::exec::cas128::host_guest_cas128(self, address, expected, new)
    }

    /// Fetch a full 4 KiB executable page in one permission check, for the VM
    /// translator's per-page instruction cache. Returns `false` if any byte of
    /// the page lacks execute permission or is unmapped.
    ///
    /// A generation bump that lands mid-check is retried rather than reported, for
    /// the same reason [`Self::fetch_into`] is: the caller's fallback is a per
    /// instruction fetch, and a `false` here that reached the translator as a
    /// failed fetch is a translation that cannot be built for a valid page.
    pub(crate) fn fetch_exec_page(&self, page_va: u64, page_bytes: &mut [u8; 4096]) -> bool {
        let mut attempts = 0_u32;
        loop {
            attempts = attempts.saturating_add(1);
            // Read before the check: the window that matters is the one the check
            // and the copy straddle, not the copy alone.
            let gen_start = self.generation();
            if self
                .pages
                .check_access(page_va, page_bytes.len(), protect::AccessKind::Execute)
                .is_err()
            {
                return false;
            }
            // The page's bytes are only known to be the arena's while the map has
            // not moved: a concurrent decommit would hand the translation of a
            // page the guest already released.
            if self.generation() == gen_start {
                // `read`, not the backend's `fetch_into`, which stops at one
                // instruction's 15 bytes and so could never fill a page.
                return self.backend.read(page_va, page_bytes).is_ok();
            }
            if attempts >= DATA_ACCESS_ATTEMPTS {
                return false;
            }
            std::thread::yield_now();
        }
    }

    /// Instruction fetch into a small stack buffer after SPC (execute permission).
    ///
    /// Same re-resolve contract as [`Self::read`], and it matters more here: the
    /// `vm` engine turns a fetch error into a guest access violation
    /// (`VmCpu::unreadable`), so an error from losing a generation race delivers a
    /// `#PF` for a page that is executable and mapped — an exec fault on a valid
    /// `.text` prologue, whose re-probe through the (retrying) read path succeeds.
    pub(crate) fn fetch_into(
        &self,
        address: u64,
        out: &mut [u8],
    ) -> Result<usize, crate::CpuError> {
        let want = out.len().min(15);
        if want == 0 {
            return Ok(0);
        }
        self.data_access("instruction fetch", address, || {
            self.fetch_attempt(address, want, out)
        })
    }

    /// One fetch attempt; see [`Self::fetch_into`].
    fn fetch_attempt(
        &self,
        address: u64,
        want: usize,
        out: &mut [u8],
    ) -> Result<usize, DataAccess> {
        // The page's bytes are only known to be the arena's while the map has not
        // moved, so the generation is compared around the copy, not before it.
        let gen_start = self.generation();
        // Fetch may shorten on the trailing edge of a mapping (same as the backend
        // default), but never past a permission boundary: try full length first,
        // then shrink until a legal prefix is found.
        let mut len = want;
        while len > 0 {
            if self
                .pages
                .check_access(address, len, protect::AccessKind::Execute)
                .is_ok()
            {
                let Some(dst) = out.get_mut(..len) else {
                    break;
                };
                if self.generation() != gen_start {
                    return Err(DataAccess::Retry);
                }
                return match self.backend.fetch_into(address, dst) {
                    Ok(got) => Ok(got),
                    Err(e) => Err(if self.generation() == gen_start {
                        DataAccess::Fault(e)
                    } else {
                        DataAccess::Retry
                    }),
                };
            }
            len = len.saturating_sub(1);
        }
        Err(DataAccess::Fault(crate::CpuError::Message(format!(
            "instruction fetch unmapped {address:#x}"
        ))))
    }

    /// Host pointer to a mapped page's data (fast TLB).
    ///
    /// Returns `None` if the page is not committed (a free/reserved page has no
    /// host backing to hand out). `PAGE_NOACCESS` also yields `None`.
    ///
    /// Prefer [`Self::page_tlb_entry`] when capability bits matter — it also
    /// returns R/W rights so a caller can enforce SPC without a second walk.
    #[must_use]
    #[cfg_attr(not(test), expect(dead_code))]
    pub(crate) fn page_data_ptr(&self, page_key: u64) -> Option<*mut u8> {
        self.page_tlb_entry(page_key).map(|e| e.host)
    }

    /// Fast page-table walk (arena soft-translate formula).
    ///
    /// Committed-only gate (same as [`Self::page_tlb_entry`] host resolution).
    /// Callers that install a TLB must still honour protect via [`PageTlbEntry`].
    #[must_use]
    #[cfg_attr(not(test), expect(dead_code))]
    pub(crate) fn page_data_ptr_walk(&self, page_key: u64) -> Option<*mut u8> {
        self.page_tlb_entry_walk(page_key).map(|e| e.host)
    }

    /// Resolve a committed page for the fast TLB: host pointer + R/W flags + gen.
    ///
    /// Fast path: direct array lookup `TLB[guest_page] = host_base + offset`,
    /// single bounds/tag check. On miss, falls back to region/page walk and
    /// fills the TLB.
    #[must_use]
    pub(crate) fn page_tlb_entry(&self, page_key: u64) -> Option<PageTlbEntry> {
        let cur_gen = self.generation();
        // Fast array TLB: single tag check, no region walk.
        if let Ok(tlb) = self.fast_tlb.read()
            && let Some(entry) = tlb.lookup(page_key, cur_gen)
        {
            return Some(entry);
        }
        let meta = self.page_protect_meta(page_key)?;
        let host = self.backend.page_data_ptr(page_key)?;
        let entry = PageTlbEntry {
            host,
            allow_r: meta.allow_r,
            allow_w: meta.allow_w,
            generation: cur_gen,
        };
        if let Ok(mut tlb) = self.fast_tlb.write() {
            tlb.insert(page_key, entry);
        }
        Some(entry)
    }

    /// Read-only walk variant of [`Self::page_tlb_entry`].
    #[must_use]
    pub(crate) fn page_tlb_entry_walk(&self, page_key: u64) -> Option<PageTlbEntry> {
        self.page_tlb_entry(page_key)
    }

    fn page_protect_meta(&self, page_key: u64) -> Option<PageProtectMeta> {
        let page_run = self.pages.lookup(page_key)?;
        if page_run.state != PageState::Committed {
            return None;
        }
        let allow_r = page_run.protect.allows_read();
        let allow_x = page_run.protect.allows_execute();
        // W-on-X: writes are denied to *compiled* code on executable pages so
        // stores cannot silently SMC under sticky/pin/TLB without going through
        // `GuestMemory::write`. This is the fast-store capability, not the
        // page's permission — `check_access` (i.e. `write`) still allows an
        // RWX page. See `mem::protect` module docs.
        let allow_w = page_run.protect.allows_soft_store();
        // NOACCESS / no usable rights → no TLB entry.
        // Keep RX pages installable for data reads (allow_r).
        if !allow_r && !allow_w && !allow_x {
            return None;
        }
        Some(PageProtectMeta { allow_r, allow_w })
    }

    /// True if any committed page in `[address, address+len)` allows execute.
    #[must_use]
    fn range_allows_execute(&self, address: u64, len: usize) -> bool {
        if len == 0 {
            return false;
        }
        let Some(end) = address.checked_add(u64::try_from(len).unwrap_or(u64::MAX)) else {
            return true;
        };
        let mut page_key = address >> backend::PAGE_SHIFT;
        let last_page_key = end.saturating_sub(1) >> backend::PAGE_SHIFT;
        while page_key <= last_page_key {
            if let Some(page_run) = self.pages.lookup(page_key) {
                if page_run.state == PageState::Committed && page_run.protect.allows_execute() {
                    return true;
                }
                let next_page_key = page_run.end_page;
                if next_page_key <= page_key {
                    page_key = page_key.saturating_add(1);
                } else {
                    page_key = next_page_key;
                }
            } else {
                page_key = page_key.saturating_add(1);
            }
        }
        false
    }
}
