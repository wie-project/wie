//! GuestMemory virtual-allocation surface: `VirtualAlloc` / `VirtualFree` /
//! `VirtualProtect` / `VirtualQuery` plus the private `va_*` reserve / commit /
//! decommit / release helpers and the allocation-span VAD query.

use super::backend::PAGE_SHIFT;
use super::vad::ERROR_MAPPED_ALIGNMENT;
use super::{
    Apart, ERROR_INVALID_ADDRESS, ERROR_INVALID_PARAMETER, ERROR_NOT_ENOUGH_MEMORY,
    GUEST_ALLOC_GRANULARITY, GuestMemBackend, MEM_COMMIT, MEM_DECOMMIT, MEM_FREE, MEM_RELEASE,
    MEM_RESERVE, MemType, MemoryBasicInformation, PAGE_SIZE, PageState, VadNode, align_down,
    align_up, protect, va_error,
};

/// Host mprotect dual-protection is always enabled.
fn host_mprotect_enabled() -> bool {
    true
}

/// Pure gate behind [`host_mprotect_enabled`], so the switch is testable
/// without mutating the process environment under the parallel test runner.
#[allow(dead_code)]
pub(super) fn host_mprotect_enabled_from(value: Option<&str>) -> bool {
    !matches!(
        value,
        Some(v) if v == "0" || v.eq_ignore_ascii_case("false") || v.eq_ignore_ascii_case("off")
    )
}

/// Host page size (cached). Guest granule remains 4 KiB.
pub(super) fn host_page_size() -> usize {
    use std::sync::OnceLock;
    static SIZE: OnceLock<usize> = OnceLock::new();
    *SIZE.get_or_init(|| {
        // SAFETY: sysconf(_SC_PAGESIZE) is thread-safe and returns a positive page size.
        #[expect(unsafe_code)]
        let sysconf_page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if sysconf_page_size > 0 {
            usize::try_from(sysconf_page_size).unwrap_or(0x1000)
        } else {
            0x1000
        }
    })
}

// POSIX PROT_* (data plane only — guest execute is never host execute).
const HOST_PROT_READ: i32 = libc::PROT_READ;
const HOST_PROT_WRITE: i32 = libc::PROT_WRITE;

/// One contiguous run of host frames that want the same host protection.
///
/// [`GuestMemory::sync_host_protect`] builds these while walking frames so the
/// host side takes one `mprotect` — and one arena lock — per run instead of per
/// frame.
#[derive(Debug, Clone, Copy)]
struct HostProtRun {
    /// First frame, as a guest VA host-page aligned off its arena base.
    start: u64,
    /// One past the last frame.
    end: u64,
    /// Guest base of the arena the run lives in; a run never spans two.
    arena_base: u64,
    /// `PROT_*` every frame of the run wants.
    prot: i32,
}

impl super::GuestMemory {
    /// `VirtualProtect` — change protect on committed pages; returns previous protect
    /// of the first page (after validating the full range).
    pub(crate) fn virtual_protect(
        &mut self,
        addr: u64,
        size: usize,
        new_protect: u32,
    ) -> Result<u32, crate::CpuError> {
        let result = self.virtual_protect_inner(addr, size, new_protect);
        // A protect is recorded whether or not it landed: a page whose protect
        // was *refused* keeps the rights its caller asked to replace, which is
        // the answer to "why does this page deny an access the guest asked for".
        super::va_history::record(
            super::va_history::VaOp::Protect,
            addr,
            u64::try_from(size).unwrap_or(u64::MAX),
            new_protect,
            result.as_ref().map_or(0, |&old| u64::from(old)),
        );
        result
    }

    fn virtual_protect_inner(
        &mut self,
        addr: u64,
        size: usize,
        new_protect: u32,
    ) -> Result<u32, crate::CpuError> {
        if size == 0 {
            return Err(va_error(ERROR_INVALID_PARAMETER, "VirtualProtect size 0"));
        }
        // Parsing *is* the validation: an unsupported `PAGE_*` cannot become a
        // `PageProtect`, so no separate `is_supported_protect` check is needed.
        let new_protect = protect::PageProtect::from_win32(new_protect).ok_or_else(|| {
            va_error(
                ERROR_INVALID_PARAMETER,
                "VirtualProtect unsupported protect",
            )
        })?;
        let page_base = align_down(addr, PAGE_SIZE);
        let end = addr
            .checked_add(
                u64::try_from(size).map_err(|_| {
                    va_error(ERROR_INVALID_PARAMETER, "VirtualProtect size overflow")
                })?,
            )
            .ok_or_else(|| va_error(ERROR_INVALID_PARAMETER, "VirtualProtect end overflow"))?;
        let page_end = align_up(end, PAGE_SIZE);
        let size_u64 = page_end.saturating_sub(page_base);
        let size_usize = usize::try_from(size_u64)
            .map_err(|_| va_error(ERROR_NOT_ENOUGH_MEMORY, "VirtualProtect size"))?;

        // Entire range must lie in one allocation and every page must be Committed.
        let node = self
            .vad
            .find(page_base)
            .ok_or_else(|| va_error(ERROR_INVALID_ADDRESS, "VirtualProtect outside allocation"))?;
        if !node.contains_range(page_base, size_u64) {
            return Err(va_error(
                ERROR_INVALID_ADDRESS,
                "VirtualProtect range crosses allocation",
            ));
        }
        let mut page = page_base >> 12;
        let last = page_end >> 12;
        let mut old_protect = protect::PageProtect::NoAccess;
        let mut first = true;
        let mut previous: Vec<(u64, u64, protect::PageProtect)> = Vec::new();
        while page < last {
            match self.pages.lookup(page) {
                Some(run) if run.state == PageState::Committed => {
                    if first {
                        old_protect = run.protect;
                        first = false;
                    }
                    let next = run.end_page.min(last);
                    if next <= page {
                        return Err(va_error(
                            ERROR_INVALID_ADDRESS,
                            "VirtualProtect corrupt pagemap",
                        ));
                    }
                    previous.push((page, next, run.protect));
                    page = next;
                }
                Some(_) => {
                    return Err(va_error(
                        ERROR_INVALID_ADDRESS,
                        "VirtualProtect on non-committed page",
                    ));
                }
                None => {
                    return Err(va_error(
                        ERROR_INVALID_ADDRESS,
                        "VirtualProtect free page in range",
                    ));
                }
            }
        }

        self.pages
            .set_range(page_base, size_usize, PageState::Committed, new_protect)?;
        self.bump_generation();
        // The host mapping is a cache of the protection table, and it must never
        // be *tighter* than the table: `write` stores through it, so a frame the
        // protect failed to widen would fault the process instead of the guest.
        // There is no partial answer here, so undo the table and report the
        // failure — a protect that errors is recoverable; a protect that lies is
        // not.
        if let Err(error) = self.sync_host_protect(page_base, size_usize) {
            self.restore_protect_runs(&previous)?;
            self.bump_generation();
            return Err(error);
        }
        Ok(old_protect.to_win32())
    }

    /// Put committed runs `[(start_page, end_page, protect)]` back into the page
    /// map — the undo half of a protection change the host mapping refused.
    fn restore_protect_runs(
        &mut self,
        runs: &[(u64, u64, protect::PageProtect)],
    ) -> Result<(), crate::CpuError> {
        for &(start_page, end_page, page_protect) in runs {
            let start_va = start_page.saturating_mul(PAGE_SIZE);
            let size = end_page
                .saturating_sub(start_page)
                .saturating_mul(PAGE_SIZE);
            let size_usize = usize::try_from(size)
                .map_err(|_| va_error(ERROR_NOT_ENOUGH_MEMORY, "protect undo size"))?;
            self.pages
                .set_range(start_va, size_usize, PageState::Committed, page_protect)?;
        }
        Ok(())
    }

    /// `VirtualQuery` — build a real `MEMORY_BASIC_INFORMATION` for `addr`.
    #[must_use]
    pub(crate) fn virtual_query(&self, addr: u64) -> MemoryBasicInformation {
        let page_va = align_down(addr, PAGE_SIZE);
        let page_key = page_va >> 12;

        // Free: not in PageMap.
        let Some(run) = self.pages.lookup(page_key) else {
            return self.query_free(page_va);
        };

        let Some(node) = self.vad.find(page_va) else {
            // PageMap entry without VAD (should not happen after bootstrap wiring).
            return self.query_free(page_va);
        };

        // Clip homogeneous run to allocation and to continuous same state/protect.
        let alloc_start_page = node.allocation_base >> 12;
        let alloc_end_page = node.end() >> 12;
        let mut run_start = run.start_page.max(alloc_start_page);
        let mut run_end = run.end_page.min(alloc_end_page);
        // Ensure query page is inside clipped run (lookup already guarantees).
        if page_key < run_start {
            run_start = page_key;
        }
        if page_key >= run_end {
            run_end = page_key.saturating_add(1);
        }

        // Extend left within allocation while same state+protect.
        while run_start > alloc_start_page {
            let prev = run_start.saturating_sub(1);
            match self.pages.lookup(prev) {
                Some(r)
                    if r.state == run.state
                        && (run.state != PageState::Committed || r.protect == run.protect) =>
                {
                    run_start = r.start_page.max(alloc_start_page);
                }
                _ => break,
            }
        }
        // Extend right.
        while run_end < alloc_end_page {
            match self.pages.lookup(run_end) {
                Some(r)
                    if r.state == run.state
                        && (run.state != PageState::Committed || r.protect == run.protect) =>
                {
                    run_end = r.end_page.min(alloc_end_page);
                }
                _ => break,
            }
        }

        let base_address = run_start.saturating_mul(PAGE_SIZE);
        let region_size = run_end.saturating_sub(run_start).saturating_mul(PAGE_SIZE);
        let (state, protect) = match run.state {
            PageState::Committed => (MEM_COMMIT, run.protect.to_win32()),
            PageState::Reserved => (MEM_RESERVE, 0),
            PageState::Free => (MEM_FREE, 0),
        };
        MemoryBasicInformation {
            base_address,
            allocation_base: node.allocation_base,
            allocation_protect: node.allocation_protect.to_win32(),
            region_size,
            state,
            protect,
            type_: node.mem_type.win32(),
        }
    }

    fn query_free(&self, page_va: u64) -> MemoryBasicInformation {
        // Free run: from this page to the next VAD or next PageMap entry.
        let page_key = page_va >> 12;
        let mut end_page = page_key.saturating_add(1);
        // Cap free-run report to allocation granularity steps for sanity, but
        // prefer next VAD base when present.
        let next_vad = self
            .vad
            .iter()
            .map(|n| n.allocation_base)
            .filter(|&b| b > page_va)
            .min();
        let next_run = self
            .pages
            .first_start_page_after(page_va >> 12)
            .map(|p| p.saturating_mul(PAGE_SIZE));

        let end_va = match (next_vad, next_run) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => {
                // Unbounded free: report one allocation granularity worth.
                page_va.saturating_add(GUEST_ALLOC_GRANULARITY)
            }
        };
        let end_page_cap = end_va >> 12;
        if end_page_cap > end_page {
            end_page = end_page_cap;
        }
        let region_size = end_page
            .saturating_sub(page_key)
            .saturating_mul(PAGE_SIZE)
            .max(PAGE_SIZE);
        MemoryBasicInformation {
            base_address: page_va,
            allocation_base: 0,
            allocation_protect: 0,
            region_size,
            state: MEM_FREE,
            protect: 0,
            type_: 0,
        }
    }

    /// Make the **host mapping follow the protection table** for
    /// `[address, address + size)`.
    ///
    /// Optional dual protection: tighten/widen host `mprotect` only for
    /// host-aligned frames where every guest 4 KiB page in the frame is
    /// committed, and derive the required host prot from those pages.
    ///
    /// Frames are relative to each arena's guest base so host pointers stay
    /// host-page aligned (soft translate: `host + (va - guest_base)`).
    /// Correctness remains SPC; this is the layer that stops the *OS* from
    /// refusing a store the guest was just granted. Disabled with
    /// `WIE_MPROTECT=0`, in which case the host mapping stays at the `mmap`
    /// default (RW) for the arena's whole life.
    ///
    /// # Errors
    ///
    /// Only one direction is fatal: a frame that **must be writable** and is
    /// not, when the `mprotect` that would have widened it failed. `write`
    /// stores through the host mapping, so such a frame turns a guest store into
    /// a SIGBUS — the guest was told "writable" and the OS disagrees, which is
    /// exactly the failure this function exists to prevent, so the protection
    /// change it belongs to is refused instead.
    ///
    /// A failed **tighten** is not an error: SPC still denies the guest, and a
    /// frame left at RW only loses defense-in-depth. Frames the arena cannot
    /// express at host granularity (a 4 KiB-only arena, or a span that is not
    /// host-page aligned) are likewise not an error — those frames are *never*
    /// tightened either, because both directions pass identical alignment tests,
    /// so they are still at the `mmap` default RW and a store is safe.
    pub(super) fn sync_host_protect(
        &mut self,
        address: u64,
        size: usize,
    ) -> Result<(), crate::CpuError> {
        if !host_mprotect_enabled() {
            return Ok(());
        }
        if size == 0 {
            return Ok(());
        }
        let host_ps = host_page_size();
        if host_ps == 0 {
            return Ok(());
        }
        let host_ps_u64 = u64::try_from(host_ps).unwrap_or(PAGE_SIZE);
        let end = address.saturating_add(u64::try_from(size).unwrap_or(0));
        // Fast path: host mprotect only ever *tightens* non-writable pages
        // (see host_prot_for_frame). A span that is entirely committed-writable
        // is therefore already at the mmap default (RW) — no syscalls at all.
        // This is the session-init case: the 512 MiB process heap + shadow map
        // as one committed RW run, so the per-frame walk below would otherwise
        // touch ~65K frames. The cache must agree that no frame in the span
        // was ever tightened — otherwise an earlier VirtualProtect left the
        // host at R while the page map says writable.
        if self.span_all_host_default_rw(address, end, host_ps_u64)
            && self
                .backend
                .span_all_frames_default_rw(address, end, host_ps_u64)
        {
            return Ok(());
        }
        // The frames are walked once and their `mprotect`s coalesced: a span
        // whose frames all want the same host protection — a 512 MiB heap
        // tightened to R, a fresh commit widened to RW — is one call over the
        // whole run instead of one call and one arena lock per 16 KiB frame.
        // The host page size comes from the cached value in [`host_page_size`]:
        // asking `sysconf` per frame was a real cost on that span.
        let mut run: Option<HostProtRun> = None;
        let mut va = address;
        while va < end {
            let Some(arena_base) = self.backend.arena_guest_base_for_va(va) else {
                // No arena covering this VA: no host mapping to follow.
                self.flush_host_prot_run(run.take(), host_ps)?;
                va = va.saturating_add(PAGE_SIZE);
                continue;
            };
            // Frames are anchored at the arena's guest base, so host pointers
            // stay host-page aligned (soft translate: `host + (va - base)`).
            let frame_off = align_down(va.saturating_sub(arena_base), host_ps_u64);
            let frame_guest = arena_base.saturating_add(frame_off);
            let prot = self.host_prot_for_frame(frame_guest, host_ps_u64);
            let frame_end = frame_guest.saturating_add(host_ps_u64);
            run = match run {
                // Extend only within one arena: a run must be expressible as a
                // single `mprotect` over one mapping.
                Some(current)
                    if current.arena_base == arena_base
                        && current.prot == prot
                        && current.end == frame_guest =>
                {
                    Some(HostProtRun {
                        end: frame_end,
                        ..current
                    })
                }
                _ => {
                    self.flush_host_prot_run(run, host_ps)?;
                    Some(HostProtRun {
                        start: frame_guest,
                        end: frame_end,
                        arena_base,
                        prot,
                    })
                }
            };
            if frame_end <= va {
                va = va.saturating_add(PAGE_SIZE);
            } else {
                va = frame_end;
            }
        }
        self.flush_host_prot_run(run, host_ps)
    }

    /// Apply one coalesced run of host frames that want the same protection.
    ///
    /// Only one direction is fatal, and it is decided per frame even though the
    /// call is per run: a frame that **must be writable** and is not, when the
    /// `mprotect` that would have widened it failed. `write` stores through the
    /// host mapping, so such a frame turns a guest store into a SIGBUS — the
    /// guest was told "writable" and the OS disagrees, which is exactly the
    /// failure this exists to prevent, so the protection change it belongs to is
    /// refused instead. A failed tighten only loses defense-in-depth: SPC still
    /// denies the guest.
    fn flush_host_prot_run(
        &mut self,
        run: Option<HostProtRun>,
        host_ps: usize,
    ) -> Result<(), crate::CpuError> {
        let Some(run) = run else {
            return Ok(());
        };
        let Ok(len) = usize::try_from(run.end.saturating_sub(run.start)) else {
            return Ok(());
        };
        if self
            .backend
            .mprotect_guest_range(run.start, len, run.prot, host_ps)
            .is_ok()
            || run.prot & HOST_PROT_WRITE == 0
        {
            return Ok(());
        }
        // A failed widening: the per-frame answer decides fatality, and a
        // failure is rare enough that the per-frame lookups cost nothing.
        let host_ps_u64 = u64::try_from(host_ps).unwrap_or(PAGE_SIZE);
        let mut frame = run.start;
        while frame < run.end {
            let already_writable = self
                .backend
                .frame_host_prot(frame)
                .is_none_or(|current| current & HOST_PROT_WRITE != 0);
            if !already_writable {
                return Err(va_error(
                    ERROR_INVALID_ADDRESS,
                    "host mprotect cannot make a writable guest page writable",
                ));
            }
            let next = frame.saturating_add(host_ps_u64);
            if next <= frame {
                break;
            }
            frame = next;
        }
        Ok(())
    }

    /// True when every host frame covering `[address, end)` wants the default
    /// host `PROT_READ | PROT_WRITE` protection.
    ///
    /// Run-based: each `lookup` returns a whole run, so this is O(runs) not
    /// O(pages) — a freshly reserved or committed multi-GiB span is a single
    /// run. Matches [`Self::host_prot_for_frame`]: `Reserved` and writable
    /// `Committed` pages always force their covering host frame to RW, and
    /// `NOACCESS` `Committed` pages also want host RW when the span is
    /// host-page-aligned (no sibling RO/RX pages share the boundary frames).
    fn span_all_host_default_rw(&self, address: u64, end: u64, host_ps: u64) -> bool {
        if end <= address {
            return true;
        }
        let host_aligned =
            host_ps != 0 && address.is_multiple_of(host_ps) && end.is_multiple_of(host_ps);
        let mut page = address >> PAGE_SHIFT;
        let last_page = end.saturating_sub(1) >> PAGE_SHIFT;
        while page <= last_page {
            let Some(run) = self.pages.lookup(page) else {
                return false;
            };
            let wants_default_rw = match run.state {
                PageState::Reserved => true,
                PageState::Committed => {
                    run.protect.allows_write()
                        || (host_aligned
                            && !run.protect.allows_read()
                            && !run.protect.allows_execute())
                }
                PageState::Free => false,
            };
            if !wants_default_rw || run.end_page <= page {
                return false;
            }
            page = run.end_page;
        }
        true
    }

    /// Host PROT flags for one host page frame covering `frame`..`frame+host_ps`.
    fn host_prot_for_frame(&self, frame: u64, host_ps: u64) -> i32 {
        // Default RW — safe under clinch.
        let mut need_r = false;
        let mut need_w = false;
        let mut any_committed = false;
        let mut uniform = true;
        let mut first_protect: Option<protect::PageProtect> = None;
        let mut page = frame;
        let end = frame.saturating_add(host_ps);
        while page < end {
            match self.pages.lookup(page >> 12) {
                Some(run) if run.state == PageState::Committed => {
                    any_committed = true;
                    if run.protect.allows_read() || run.protect.allows_execute() {
                        need_r = true;
                    }
                    if run.protect.allows_write() {
                        need_w = true;
                    }
                    match first_protect {
                        None => first_protect = Some(run.protect),
                        Some(p) if p != run.protect => uniform = false,
                        _ => {}
                    }
                    page = page.saturating_add(PAGE_SIZE);
                }
                Some(_) | None => {
                    // Reserved/free inside frame → keep host RW so SPC alone gates.
                    return HOST_PROT_READ | HOST_PROT_WRITE;
                }
            }
        }
        if !any_committed {
            return HOST_PROT_READ | HOST_PROT_WRITE;
        }
        if !uniform {
            // Mixed guest protects: host union of R/W needs (never RX host tricks).
            let mut p = 0;
            if need_r {
                p |= HOST_PROT_READ;
            }
            if need_w {
                p |= HOST_PROT_WRITE;
            }
            if p == 0 {
                // All NOACCESS-like: still leave host RW so we can re-protect later
                // without faulting the emulator; SPC denies guest.
                return HOST_PROT_READ | HOST_PROT_WRITE;
            }
            return p;
        }
        // Uniform: optional tighten.
        match first_protect {
            Some(p) if p.allows_write() => HOST_PROT_READ | HOST_PROT_WRITE,
            Some(p) if p.allows_read() || p.allows_execute() => HOST_PROT_READ,
            _ => HOST_PROT_READ | HOST_PROT_WRITE,
        }
    }

    /// Map pages of a section's host backing into this address space as a
    /// **borrowed** view, and return its guest base.
    ///
    /// The view is an ordinary `MEM_MAPPED` allocation as far as the guest is
    /// concerned — `VirtualQuery` describes it, the software page map enforces
    /// its protection, `UnmapViewOfFile` releases it — but the bytes are the
    /// section's own host pages, not a copy: every view of one section, in every
    /// session, reads back what every other view wrote. That is what Windows
    /// does and what Chromium's ipcz `NodeLinkMemory` needs (a Mojo memory block
    /// is an anonymous pagefile-backed section). See [`SharedPages`].
    ///
    /// `at` is the base the caller wants, 0 for any. It and `offset` must be at
    /// the 64 KiB allocation granularity (Windows' own rule), and `len` is rounded up to one so the whole view is
    /// one guest allocation of the section's pages.
    ///
    /// # Errors
    /// Unsupported `protect`, an unaligned or out-of-section range, no free
    /// guest VA or an occupied `at`, or the backend refusing the mapping.
    pub(crate) fn map_shared(
        &mut self,
        at: u64,
        pages: &std::sync::Arc<super::SharedPages>,
        offset: u64,
        len: usize,
        protect: u32,
    ) -> Result<u64, crate::CpuError> {
        let protect = protect::PageProtect::from_win32(protect)
            .ok_or_else(|| va_error(ERROR_INVALID_PARAMETER, "map_shared unsupported protect"))?;
        if len == 0 {
            return Err(va_error(ERROR_INVALID_PARAMETER, "map_shared size 0"));
        }
        // A view is one guest allocation: Windows keeps its offset at the 64 KiB
        // allocation granularity, and rounding its length up to one too keeps
        // every guest page of the view inside the section's own pages (and the
        // VAD node, the page map and the arena describing the same span).
        let granule = usize::try_from(GUEST_ALLOC_GRANULARITY).unwrap_or(0x1_0000);
        let offset_usize = usize::try_from(offset)
            .map_err(|_| va_error(ERROR_INVALID_PARAMETER, "view offset does not fit usize"))?;
        if !offset_usize.is_multiple_of(granule) {
            return Err(va_error(
                ERROR_INVALID_PARAMETER,
                "view offset is not at the allocation granularity",
            ));
        }
        let mapped_len = len
            .checked_add(granule.saturating_sub(1))
            .map(|padded| padded & !(granule - 1))
            .ok_or_else(|| va_error(ERROR_NOT_ENOUGH_MEMORY, "view length overflow"))?;
        if offset_usize.saturating_add(mapped_len) > pages.len() {
            return Err(va_error(
                ERROR_INVALID_PARAMETER,
                "view runs past the end of the section",
            ));
        }
        if !at.is_multiple_of(GUEST_ALLOC_GRANULARITY) {
            return Err(va_error(
                ERROR_MAPPED_ALIGNMENT,
                "view base is not at the allocation granularity",
            ));
        }
        let (base, size_u64) = self.align_reserve_request(at, mapped_len)?;
        self.ensure_pages_free(base, size_u64)?;
        self.backend
            .map_shared(base, mapped_len, pages, offset_usize)?;
        self.pages
            .set_range(base, mapped_len, PageState::Committed, protect)?;
        self.vad.insert(VadNode {
            allocation_base: base,
            size: size_u64,
            allocation_protect: protect,
            mem_type: MemType::Mapped,
            owns_host: false,
        })?;
        self.bump_generation();
        // No `sync_host_protect`: the host pages belong to every view of the
        // section, so narrowing them here would narrow them under the others.
        // Guest rights are the page map's and the mirror's business.
        Ok(base)
    }

    /// `VirtualAlloc` — reserve and/or commit private pages.
    ///
    /// Returns the allocation base (reserve) or the committed region base.
    pub(crate) fn virtual_alloc(
        &mut self,
        addr: u64,
        size: usize,
        alloc_type: u32,
        protect: u32,
    ) -> Result<u64, crate::CpuError> {
        self.virtual_alloc_with_requirements(addr, size, alloc_type, protect, 0, 0, 0)
    }

    /// `VirtualAlloc` / `VirtualAlloc2` with optional `MEM_ADDRESS_REQUIREMENTS`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn virtual_alloc_with_requirements(
        &mut self,
        addr: u64,
        size: usize,
        alloc_type: u32,
        protect: u32,
        lowest: u64,
        highest: u64,
        alignment: u64,
    ) -> Result<u64, crate::CpuError> {
        let mut do_reserve = (alloc_type & MEM_RESERVE) != 0;
        let do_commit = (alloc_type & MEM_COMMIT) != 0;
        let reserve_placeholder = (alloc_type & super::vad::MEM_RESERVE_PLACEHOLDER) != 0;
        let replace_placeholder = (alloc_type & super::vad::MEM_REPLACE_PLACEHOLDER) != 0;
        // Windows / Wine: `VirtualAlloc(NULL, size, MEM_COMMIT, …)` without
        // MEM_RESERVE is treated as RESERVE|COMMIT (7za LZMA dictionaries).
        if do_commit && !do_reserve && addr == 0 {
            do_reserve = true;
        }
        if size == 0 || (!do_reserve && !do_commit) {
            return Err(va_error(
                ERROR_INVALID_PARAMETER,
                "VirtualAlloc size/type invalid",
            ));
        }
        if reserve_placeholder && (do_commit || replace_placeholder) {
            return Err(va_error(
                ERROR_INVALID_PARAMETER,
                "VirtualAlloc placeholder flags conflict",
            ));
        }
        // A hint about where to look for room, which changes no result a guest
        // may rely on. Delphi asks for it with every large block.
        const MEM_TOP_DOWN: u32 = 0x10_0000;
        // Reject unknown type bits beyond these.
        let known = MEM_RESERVE
            | MEM_COMMIT
            | MEM_TOP_DOWN
            | super::vad::MEM_RESERVE_PLACEHOLDER
            | super::vad::MEM_REPLACE_PLACEHOLDER;
        if alloc_type & !known != 0 {
            return Err(va_error(
                ERROR_INVALID_PARAMETER,
                "VirtualAlloc unsupported allocation type flags",
            ));
        }
        // Parsing is the validation (see `virtual_protect`); the typed value
        // then flows to the reserve/commit helpers so they cannot be handed an
        // unvalidated or wrongly-encoded protection.
        let protect = protect::PageProtect::from_win32(protect)
            .ok_or_else(|| va_error(ERROR_INVALID_PARAMETER, "VirtualAlloc unsupported protect"))?;

        let (op, result) = if reserve_placeholder {
            (
                super::va_history::VaOp::Reserve,
                self.va_reserve_placeholder(addr, size, protect, lowest, highest, alignment),
            )
        } else if replace_placeholder {
            (
                if do_commit {
                    super::va_history::VaOp::ReserveCommit
                } else {
                    super::va_history::VaOp::Reserve
                },
                self.va_replace_placeholder(addr, size, do_commit, protect),
            )
        } else if do_reserve && do_commit {
            (
                super::va_history::VaOp::ReserveCommit,
                self.va_reserve_and_commit_req(addr, size, protect, lowest, highest, alignment),
            )
        } else if do_reserve {
            (
                super::va_history::VaOp::Reserve,
                self.va_reserve_only_req(addr, size, protect, lowest, highest, alignment),
            )
        } else {
            (
                super::va_history::VaOp::Commit,
                self.va_commit_only(addr, size, protect),
            )
        };
        // Recorded after the fact, including the failures: a page that is
        // `Reserved` because its commit was refused is a different bug from one
        // that was decommitted, and only this record tells them apart.
        super::va_history::record(
            op,
            match &result {
                Ok(base) => *base,
                Err(_) => addr,
            },
            u64::try_from(size).unwrap_or(u64::MAX),
            alloc_type,
            result.as_ref().copied().unwrap_or(0),
        );
        result
    }

    /// `VirtualFree` — decommit pages or release a whole allocation. `apart` is
    /// for whoever else maps the pages.
    pub(crate) fn virtual_free(
        &mut self,
        addr: u64,
        size: usize,
        free_type: u32,
        apart: Apart<'_>,
    ) -> Result<(), crate::CpuError> {
        let decommit = (free_type & MEM_DECOMMIT) != 0;
        let release = (free_type & MEM_RELEASE) != 0;
        if decommit == release {
            // Exactly one of DECOMMIT or RELEASE.
            return Err(va_error(
                ERROR_INVALID_PARAMETER,
                "VirtualFree type must be DECOMMIT or RELEASE",
            ));
        }
        if release {
            let preserve_placeholder = (free_type & super::vad::MEM_PRESERVE_PLACEHOLDER) != 0;
            let coalesce_placeholders = (free_type & super::vad::MEM_COALESCE_PLACEHOLDERS) != 0;
            if preserve_placeholder && coalesce_placeholders {
                return Err(va_error(
                    ERROR_INVALID_PARAMETER,
                    "VirtualFree placeholder flags conflict",
                ));
            }
            if preserve_placeholder {
                let result = self.va_preserve_placeholder(addr, size);
                super::va_history::record(
                    super::va_history::VaOp::Release,
                    addr,
                    u64::try_from(size).unwrap_or(u64::MAX),
                    free_type,
                    u64::from(result.is_ok()),
                );
                return result;
            }
            if coalesce_placeholders {
                let result = self.va_coalesce_placeholders(addr, size);
                super::va_history::record(
                    super::va_history::VaOp::Release,
                    addr,
                    u64::try_from(size).unwrap_or(u64::MAX),
                    free_type,
                    u64::from(result.is_ok()),
                );
                return result;
            }
            if size != 0 {
                return Err(va_error(
                    ERROR_INVALID_PARAMETER,
                    "VirtualFree MEM_RELEASE requires size 0",
                ));
            }
            let result = self.va_release(addr);
            super::va_history::record(
                super::va_history::VaOp::Release,
                addr,
                0,
                free_type,
                u64::from(result.is_ok()),
            );
            return result;
        }
        let result = self.va_decommit(addr, size, apart);
        super::va_history::record(
            super::va_history::VaOp::Decommit,
            addr,
            u64::try_from(size).unwrap_or(u64::MAX),
            free_type,
            u64::from(result.is_ok()),
        );
        result
    }

    /// Reserve a placeholder range (no host storage until `MEM_REPLACE_PLACEHOLDER`).
    fn va_reserve_placeholder(
        &mut self,
        addr: u64,
        size: usize,
        protect: protect::PageProtect,
        lowest: u64,
        highest: u64,
        alignment: u64,
    ) -> Result<u64, crate::CpuError> {
        let (base, size_u64) =
            self.align_reserve_request_req(addr, size, lowest, highest, alignment)?;
        self.ensure_pages_free(base, size_u64)?;
        let size_usize = usize::try_from(size_u64).map_err(|_| {
            va_error(
                ERROR_NOT_ENOUGH_MEMORY,
                "placeholder size does not fit usize",
            )
        })?;
        self.pages.set_range(
            base,
            size_usize,
            PageState::Reserved,
            protect::PageProtect::NoAccess,
        )?;
        self.vad.insert(VadNode {
            allocation_base: base,
            size: size_u64,
            allocation_protect: protect,
            mem_type: MemType::Private,
            owns_host: false,
        })?;
        self.bump_generation();
        Ok(base)
    }

    /// Replace an existing placeholder range with a real host-backed allocation.
    fn va_replace_placeholder(
        &mut self,
        addr: u64,
        size: usize,
        do_commit: bool,
        protect: protect::PageProtect,
    ) -> Result<u64, crate::CpuError> {
        if addr == 0 {
            return Err(va_error(
                ERROR_INVALID_PARAMETER,
                "MEM_REPLACE_PLACEHOLDER requires non-null address",
            ));
        }
        let (base, size_u64) = self.align_reserve_request(addr, size)?;
        let end = base
            .checked_add(size_u64)
            .ok_or_else(|| va_error(ERROR_INVALID_PARAMETER, "replace placeholder overflow"))?;
        let node = self
            .vad
            .find(base)
            .cloned()
            .filter(|n| {
                n.mem_type == MemType::Private && !n.owns_host && n.contains_range(base, size_u64)
            })
            .ok_or_else(|| {
                va_error(
                    ERROR_INVALID_ADDRESS,
                    "MEM_REPLACE_PLACEHOLDER target is not a placeholder",
                )
            })?;
        let size_usize = usize::try_from(size_u64)
            .map_err(|_| va_error(ERROR_NOT_ENOUGH_MEMORY, "replace size does not fit usize"))?;
        let perms = if do_commit {
            protect.to_rwx().bits()
        } else {
            crate::RwxPerms::ALL.bits()
        };
        self.backend.map(base, size_usize, perms)?;
        let _ = self.vad.remove_base(node.allocation_base);
        if base > node.allocation_base {
            self.vad.insert(VadNode {
                allocation_base: node.allocation_base,
                size: base.saturating_sub(node.allocation_base),
                allocation_protect: node.allocation_protect,
                mem_type: MemType::Private,
                owns_host: false,
            })?;
        }
        if end < node.end() {
            self.vad.insert(VadNode {
                allocation_base: end,
                size: node.end().saturating_sub(end),
                allocation_protect: node.allocation_protect,
                mem_type: MemType::Private,
                owns_host: false,
            })?;
        }
        let (page_state, page_prot) = if do_commit {
            (PageState::Committed, protect)
        } else {
            (PageState::Reserved, protect::PageProtect::NoAccess)
        };
        self.pages
            .set_range(base, size_usize, page_state, page_prot)?;
        self.vad.insert(VadNode {
            allocation_base: base,
            size: size_u64,
            allocation_protect: protect,
            mem_type: MemType::Private,
            owns_host: true,
        })?;
        self.bump_generation();
        self.sync_host_protect(base, size_usize)?;
        Ok(base)
    }

    /// `VirtualFree(addr, size, MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER)`:
    /// splits a placeholder at `[addr, addr+size)` or turns a host-backed
    /// allocation back into a placeholder.
    fn va_preserve_placeholder(&mut self, addr: u64, size: usize) -> Result<(), crate::CpuError> {
        if size == 0 {
            return Err(va_error(
                ERROR_INVALID_PARAMETER,
                "MEM_PRESERVE_PLACEHOLDER requires non-zero size",
            ));
        }
        let base = align_down(addr, PAGE_SIZE);
        let end = align_up(
            addr.checked_add(
                u64::try_from(size)
                    .map_err(|_| va_error(ERROR_INVALID_PARAMETER, "preserve size overflow"))?,
            )
            .ok_or_else(|| va_error(ERROR_INVALID_PARAMETER, "preserve end overflow"))?,
            PAGE_SIZE,
        );
        let span = end.saturating_sub(base);
        let node = self
            .vad
            .find(base)
            .cloned()
            .filter(|n| n.contains_range(base, span))
            .ok_or_else(|| {
                va_error(
                    ERROR_INVALID_ADDRESS,
                    "MEM_PRESERVE_PLACEHOLDER outside allocation",
                )
            })?;
        if node.mem_type == MemType::Private && !node.owns_host {
            // Split placeholder VAD into up to 3 placeholder VADs.
            let _ = self.vad.remove_base(node.allocation_base);
            if base > node.allocation_base {
                self.vad.insert(VadNode {
                    allocation_base: node.allocation_base,
                    size: base.saturating_sub(node.allocation_base),
                    allocation_protect: node.allocation_protect,
                    mem_type: MemType::Private,
                    owns_host: false,
                })?;
            }
            self.vad.insert(VadNode {
                allocation_base: base,
                size: span,
                allocation_protect: node.allocation_protect,
                mem_type: MemType::Private,
                owns_host: false,
            })?;
            if end < node.end() {
                self.vad.insert(VadNode {
                    allocation_base: end,
                    size: node.end().saturating_sub(end),
                    allocation_protect: node.allocation_protect,
                    mem_type: MemType::Private,
                    owns_host: false,
                })?;
            }
            self.bump_generation();
            return Ok(());
        }
        if node.allocation_base != base || node.size != span {
            return Err(va_error(
                ERROR_INVALID_ADDRESS,
                "MEM_PRESERVE_PLACEHOLDER on real allocation requires exact span",
            ));
        }
        let size_usize = usize::try_from(span)
            .map_err(|_| va_error(ERROR_NOT_ENOUGH_MEMORY, "preserve size"))?;
        self.bump_generation();
        self.pages.set_range(
            base,
            size_usize,
            PageState::Reserved,
            protect::PageProtect::NoAccess,
        )?;
        let _ = self.vad.remove_base(base);
        if node.owns_host {
            self.backend.unmap_range(base, size_usize);
        }
        self.vad.insert(VadNode {
            allocation_base: base,
            size: span,
            allocation_protect: protect::PageProtect::NoAccess,
            mem_type: MemType::Private,
            owns_host: false,
        })?;
        Ok(())
    }

    /// `VirtualFree(addr, size, MEM_RELEASE | MEM_COALESCE_PLACEHOLDERS)`:
    /// merges adjacent placeholder VADs covering `[addr, addr+size)`.
    fn va_coalesce_placeholders(&mut self, addr: u64, size: usize) -> Result<(), crate::CpuError> {
        if size == 0 {
            return Err(va_error(
                ERROR_INVALID_PARAMETER,
                "MEM_COALESCE_PLACEHOLDERS requires non-zero size",
            ));
        }
        let base = align_down(addr, PAGE_SIZE);
        let end = align_up(
            addr.checked_add(
                u64::try_from(size)
                    .map_err(|_| va_error(ERROR_INVALID_PARAMETER, "coalesce size overflow"))?,
            )
            .ok_or_else(|| va_error(ERROR_INVALID_PARAMETER, "coalesce end overflow"))?,
            PAGE_SIZE,
        );
        let mut cursor = base;
        let mut bases = Vec::new();
        while cursor < end {
            let Some(node) = self.vad.find_base(cursor) else {
                return Err(va_error(
                    ERROR_INVALID_ADDRESS,
                    "MEM_COALESCE_PLACEHOLDERS gap in range",
                ));
            };
            if node.mem_type != MemType::Private || node.owns_host || node.end() > end {
                return Err(va_error(
                    ERROR_INVALID_ADDRESS,
                    "MEM_COALESCE_PLACEHOLDERS non-placeholder in range",
                ));
            }
            bases.push(node.allocation_base);
            cursor = node.end();
        }
        for b in bases {
            let _ = self.vad.remove_base(b);
        }
        self.vad.insert(VadNode {
            allocation_base: base,
            size: end.saturating_sub(base),
            allocation_protect: protect::PageProtect::NoAccess,
            mem_type: MemType::Private,
            owns_host: false,
        })?;
        self.bump_generation();
        Ok(())
    }

    /// Whether `addr` is the base of a placeholder (no host backing).
    pub(crate) fn is_placeholder_at(&self, addr: u64) -> bool {
        self.vad
            .find(addr)
            .is_some_and(|n| n.mem_type == MemType::Private && !n.owns_host)
    }

    fn va_reserve_only_req(
        &mut self,
        addr: u64,
        size: usize,
        protect: protect::PageProtect,
        lowest: u64,
        highest: u64,
        alignment: u64,
    ) -> Result<u64, crate::CpuError> {
        let (base, size_u64) =
            self.align_reserve_request_req(addr, size, lowest, highest, alignment)?;
        self.ensure_pages_free(base, size_u64)?;
        // Host storage: RESERVE creates one demand-zero arena for the full span.
        let size_usize = usize::try_from(size_u64)
            .map_err(|_| va_error(ERROR_NOT_ENOUGH_MEMORY, "reserve size does not fit usize"))?;
        // Host RW; SPC uses Reserved so guest cannot touch until commit.
        self.backend
            .map(base, size_usize, crate::RwxPerms::ALL.bits())?;
        self.pages.set_range(
            base,
            size_usize,
            PageState::Reserved,
            protect::PageProtect::NoAccess,
        )?;
        self.vad.insert(VadNode {
            allocation_base: base,
            size: size_u64,
            allocation_protect: protect,
            mem_type: MemType::Private,
            owns_host: true,
        })?;
        self.bump_generation();
        self.sync_host_protect(base, size_usize)?;
        Ok(base)
    }

    fn va_reserve_and_commit_req(
        &mut self,
        addr: u64,
        size: usize,
        protect: protect::PageProtect,
        lowest: u64,
        highest: u64,
        alignment: u64,
    ) -> Result<u64, crate::CpuError> {
        let (base, size_u64) =
            self.align_reserve_request_req(addr, size, lowest, highest, alignment)?;
        self.ensure_pages_free(base, size_u64)?;
        let size_usize = usize::try_from(size_u64)
            .map_err(|_| va_error(ERROR_NOT_ENOUGH_MEMORY, "alloc size does not fit usize"))?;
        // Host storage for full span.
        self.backend
            .map(base, size_usize, protect.to_rwx().bits())?;
        self.pages
            .set_range(base, size_usize, PageState::Committed, protect)?;
        self.vad.insert(VadNode {
            allocation_base: base,
            size: size_u64,
            allocation_protect: protect,
            mem_type: MemType::Private,
            owns_host: true,
        })?;
        self.bump_generation();
        self.sync_host_protect(base, size_usize)?;
        Ok(base)
    }

    fn va_commit_only(
        &mut self,
        addr: u64,
        size: usize,
        protect: protect::PageProtect,
    ) -> Result<u64, crate::CpuError> {
        if addr == 0 {
            // COMMIT with NULL address is not supported without RESERVE.
            return Err(va_error(
                ERROR_INVALID_PARAMETER,
                "VirtualAlloc COMMIT requires address or RESERVE",
            ));
        }
        let page_base = align_down(addr, PAGE_SIZE);
        let end = addr
            .checked_add(
                u64::try_from(size)
                    .map_err(|_| va_error(ERROR_INVALID_PARAMETER, "commit size overflow"))?,
            )
            .ok_or_else(|| va_error(ERROR_INVALID_PARAMETER, "commit end overflow"))?;
        let page_end = align_up(end, PAGE_SIZE);
        let size_u64 = page_end.saturating_sub(page_base);
        let size_usize = usize::try_from(size_u64)
            .map_err(|_| va_error(ERROR_NOT_ENOUGH_MEMORY, "commit size"))?;

        let node = self.vad.find(page_base).ok_or_else(|| {
            va_error(
                ERROR_INVALID_ADDRESS,
                "VirtualAlloc COMMIT without prior RESERVE",
            )
        })?;
        if !node.contains_range(page_base, size_u64) {
            return Err(va_error(
                ERROR_INVALID_ADDRESS,
                "VirtualAlloc COMMIT range outside allocation",
            ));
        }
        // All pages must be Reserved or already Committed under this allocation.
        let mut page = page_base >> 12;
        let last = page_end >> 12;
        while page < last {
            match self.pages.lookup(page) {
                Some(run)
                    if run.state == PageState::Reserved || run.state == PageState::Committed =>
                {
                    let next = run.end_page.min(last);
                    if next <= page {
                        return Err(va_error(
                            ERROR_INVALID_ADDRESS,
                            "VirtualAlloc COMMIT corrupt pagemap",
                        ));
                    }
                    page = next;
                }
                _ => {
                    return Err(va_error(
                        ERROR_INVALID_ADDRESS,
                        "VirtualAlloc COMMIT on free page",
                    ));
                }
            }
        }

        // Storage already present from RESERVE; only re-map if somehow missing.
        if self.backend.page_data_ptr_walk(page_base >> 12).is_none() {
            self.backend
                .map(page_base, size_usize, protect.to_rwx().bits())?;
        }
        self.pages
            .set_range(page_base, size_usize, PageState::Committed, protect)?;
        self.bump_generation();
        // A commit *grants* access where the page map previously denied it, so
        // the host mapping has to be brought up to the same rights before the
        // guest can store there (a frame a previous protect tightened to R would
        // otherwise fault the store). Same undo-or-report rule as a protect.
        if let Err(error) = self.sync_host_protect(page_base, size_usize) {
            self.pages.set_range(
                page_base,
                size_usize,
                PageState::Reserved,
                protect::PageProtect::NoAccess,
            )?;
            self.bump_generation();
            return Err(error);
        }
        Ok(page_base)
    }

    fn va_decommit(
        &mut self,
        addr: u64,
        size: usize,
        apart: Apart<'_>,
    ) -> Result<(), crate::CpuError> {
        if size == 0 {
            return Err(va_error(
                ERROR_INVALID_PARAMETER,
                "VirtualFree DECOMMIT size 0",
            ));
        }
        let page_base = align_down(addr, PAGE_SIZE);
        let end = addr
            .checked_add(
                u64::try_from(size)
                    .map_err(|_| va_error(ERROR_INVALID_PARAMETER, "decommit size"))?,
            )
            .ok_or_else(|| va_error(ERROR_INVALID_PARAMETER, "decommit overflow"))?;
        let page_end = align_up(end, PAGE_SIZE);
        let size_u64 = page_end.saturating_sub(page_base);
        let size_usize = usize::try_from(size_u64)
            .map_err(|_| va_error(ERROR_NOT_ENOUGH_MEMORY, "decommit size"))?;

        let node = self
            .vad
            .find(page_base)
            .ok_or_else(|| va_error(ERROR_INVALID_ADDRESS, "DECOMMIT outside allocation"))?;
        if !node.contains_range(page_base, size_u64) {
            return Err(va_error(
                ERROR_INVALID_ADDRESS,
                "DECOMMIT range crosses allocation",
            ));
        }
        // Transactional: every page must belong to this allocation (already checked)
        // and be Reserved or Committed (free is invalid).
        let mut page = page_base >> 12;
        let last = page_end >> 12;
        let mut previous: Vec<(u64, u64, protect::PageProtect)> = Vec::new();
        while page < last {
            match self.pages.lookup(page) {
                Some(run)
                    if run.state == PageState::Reserved || run.state == PageState::Committed =>
                {
                    let next = run.end_page.min(last);
                    if next <= page {
                        return Err(va_error(ERROR_INVALID_ADDRESS, "DECOMMIT corrupt pagemap"));
                    }
                    if run.state == PageState::Committed {
                        previous.push((page, next, run.protect));
                    }
                    page = next;
                }
                _ => {
                    return Err(va_error(
                        ERROR_INVALID_ADDRESS,
                        "DECOMMIT free page in range",
                    ));
                }
            }
        }

        // Order matters, and it is the opposite of the obvious one. `discard_range`
        // zeros the guest bytes by storing through the *host* mapping, so the host
        // frames must be writable before it runs. Marking the span Reserved first
        // then syncing does that: `host_prot_for_frame` answers RW for a reserved
        // page. Zeroing first and syncing afterwards is a process kill (measured:
        // SIGBUS) whenever a previous `VirtualProtect(PAGE_READONLY)` tightened the
        // frame — the decommit would store into PROT_READ host pages.
        self.pages.set_range(
            page_base,
            size_usize,
            PageState::Reserved,
            protect::PageProtect::NoAccess,
        )?;
        if let Err(error) = self.sync_host_protect(page_base, size_usize) {
            self.restore_protect_runs(&previous)?;
            return Err(error);
        }
        self.backend
            .discard_range(page_base, size_usize, true, apart)?;
        self.bump_generation();
        Ok(())
    }

    /// Drop host mappings of guest pages the host touched (VM footprint).
    pub(crate) fn reclaim_host_maps(&mut self) -> usize {
        self.backend.reclaim_host_maps()
    }

    fn va_release(&mut self, addr: u64) -> Result<(), crate::CpuError> {
        let node =
            self.vad.find_base(addr).cloned().ok_or_else(|| {
                va_error(ERROR_INVALID_ADDRESS, "MEM_RELEASE not allocation base")
            })?;
        let size_usize = usize::try_from(node.size)
            .map_err(|_| va_error(ERROR_NOT_ENOUGH_MEMORY, "release size"))?;
        // Bump generation BEFORE unmap so concurrent readers see the change
        // and abort their generation-guarded access before the arena is freed.
        self.bump_generation();
        self.pages.set_range(
            node.allocation_base,
            size_usize,
            PageState::Free,
            protect::PageProtect::NoAccess,
        )?;
        let _ = self.vad.remove_base(addr);
        self.backend.unmap_range(node.allocation_base, size_usize);
        Ok(())
    }

    fn align_reserve_request(&self, addr: u64, size: usize) -> Result<(u64, u64), crate::CpuError> {
        self.align_reserve_request_req(addr, size, 0, 0, 0)
    }

    fn align_reserve_request_req(
        &self,
        addr: u64,
        size: usize,
        lowest: u64,
        highest: u64,
        alignment: u64,
    ) -> Result<(u64, u64), crate::CpuError> {
        let size_u64 = u64::try_from(size)
            .map_err(|_| va_error(ERROR_INVALID_PARAMETER, "size does not fit u64"))?;
        if addr == 0 {
            let rounded = align_up(size_u64, GUEST_ALLOC_GRANULARITY);
            if rounded == 0 {
                return Err(va_error(ERROR_INVALID_PARAMETER, "reserve size 0"));
            }
            let base = self
                .vad
                .find_free_region_with_requirements(
                    rounded,
                    lowest,
                    highest,
                    alignment,
                    &|start_page, end_page| self.pages.first_run_in(start_page, end_page),
                )
                .ok_or_else(|| va_error(ERROR_NOT_ENOUGH_MEMORY, "no free guest VA for reserve"))?;
            return Ok((base, rounded));
        }
        let base = align_down(addr, GUEST_ALLOC_GRANULARITY);
        let end = addr
            .checked_add(size_u64)
            .ok_or_else(|| va_error(ERROR_INVALID_PARAMETER, "reserve end overflow"))?;
        let end_aligned = align_up(end, GUEST_ALLOC_GRANULARITY);
        let span = end_aligned.saturating_sub(base);
        if span == 0 {
            return Err(va_error(ERROR_INVALID_PARAMETER, "reserve span 0"));
        }
        Ok((base, span))
    }

    fn ensure_pages_free(&self, base: u64, size: u64) -> Result<(), crate::CpuError> {
        let end = base.saturating_add(size);
        if self.pages.first_run_in(base >> 12, end >> 12).is_some() {
            return Err(va_error(
                ERROR_INVALID_ADDRESS,
                "reserve over non-free page",
            ));
        }
        if self.vad.overlaps(base, size) {
            return Err(va_error(ERROR_INVALID_ADDRESS, "reserve over existing VAD"));
        }
        Ok(())
    }
}
