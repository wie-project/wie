//! Contiguous anonymous `mmap` storage backend (sole runtime path).
//!
//! Each guest `map` becomes one demand-zero arena. Soft translate via
//! [`super::arena::ArenaSet`]. Radix page tables are not used: page host
//! pointers are computed as `host + (va - guest_base)`.

use super::arena::{Apart, ArenaSet};
use super::backend::{GuestMemBackend, check_map_args};
use crate::CpuError;

/// Guest memory where every mapped range is a single anonymous arena.
pub struct MmapArenaBackend {
    arenas: ArenaSet,
}

use super::arena::HostExtent;

impl Default for MmapArenaBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for MmapArenaBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MmapArenaBackend")
            .field("arenas", &self.arenas)
            .finish()
    }
}

impl MmapArenaBackend {
    /// Empty backend (no arenas).
    #[must_use]
    pub fn new() -> Self {
        Self {
            arenas: ArenaSet::new(),
        }
    }

    /// Host base of the arena containing `va`, if any.
    #[must_use]
    pub(super) fn arena_host_base_for_va(&self, va: u64) -> Option<u64> {
        self.arenas.arena_host_base_for_va(va)
    }

    /// Guest base of the arena containing `va`, if any.
    #[must_use]
    pub(super) fn arena_guest_base_for_va(&self, va: u64) -> Option<u64> {
        self.arenas.arena_guest_base_for_va(va)
    }

    /// True when every host frame in `[address, end)` is at the mmap default
    /// (RW) per the per-frame host-prot cache. Pure lookups, no syscalls.
    #[must_use]
    pub(super) fn span_all_frames_default_rw(&self, address: u64, end: u64, host_ps: u64) -> bool {
        self.arenas
            .span_all_frames_default_rw(address, end, host_ps)
    }

    /// Last host protection applied to the frame starting at `frame_guest`;
    /// `None` means the `mmap` default (RW). Pure lookup, no syscall.
    #[must_use]
    pub(super) fn frame_host_prot(&self, frame_guest: u64) -> Option<i32> {
        self.arenas.frame_host_prot(frame_guest)
    }

    /// MEM_RELEASE: munmap exact reservation arena.
    pub(super) fn unmap_range(&mut self, address: u64, size: usize) {
        self.arenas.unmap_exact(address, size);
    }

    /// See [`ArenaSet::reclaim_host_maps`].
    pub(super) fn reclaim_host_maps(&mut self) -> usize {
        self.arenas.reclaim_host_maps()
    }

    /// See [`ArenaSet::discard_range`]. The mapping stays.
    pub(super) fn discard_range(
        &self,
        address: u64,
        size: usize,
        keep_zero: bool,
        apart: Apart<'_>,
    ) -> Result<(), CpuError> {
        self.arenas.discard_range(address, size, keep_zero, apart)
    }

    /// Map a file privately (see [`ArenaSet::map_file`]).
    pub(super) fn map_file(
        &mut self,
        address: u64,
        size: usize,
        file: &std::fs::File,
    ) -> Result<(), CpuError> {
        self.arenas.map_file(address, size, file)
    }

    /// Map a borrowed view of a section's pages (see [`ArenaSet::map_shared`]).
    pub(super) fn map_shared(
        &mut self,
        address: u64,
        size: usize,
        pages: &std::sync::Arc<super::shared::SharedPages>,
        offset: usize,
    ) -> Result<(), CpuError> {
        self.arenas.map_shared(address, size, pages, offset)
    }

    /// Optional dual-protection `mprotect` on arena-backed guest range.
    pub(super) fn mprotect_guest_range(
        &mut self,
        address: u64,
        size: usize,
        prot: i32,
        host_ps: usize,
    ) -> Result<(), ()> {
        self.arenas
            .mprotect_guest_range(address, size, prot, host_ps)
    }
}

impl MmapArenaBackend {
    /// See [`ArenaSet::host_extent`].
    pub(crate) fn host_extent(&self, va: u64) -> Option<HostExtent> {
        self.arenas.host_extent(va)
    }

    /// See [`ArenaSet::resident_bytes`].
    pub(super) fn resident_bytes(&self, ranges: &[(u64, u64)]) -> u64 {
        self.arenas.resident_bytes(ranges)
    }

    /// See [`ArenaSet::spans`].
    pub(super) fn arenas(&self) -> Vec<(u64, usize, usize, bool)> {
        self.arenas.spans()
    }

    /// See [`ArenaSet::removed`].
    pub(crate) fn arenas_removed(&self) -> u64 {
        self.arenas.removed()
    }

    /// See [`ArenaSet::removed_since`].
    pub(crate) fn arenas_removed_since(&self, seen: u64) -> Option<impl Iterator<Item = u64> + '_> {
        self.arenas.removed_since(seen)
    }
}

impl GuestMemBackend for MmapArenaBackend {
    fn map(&mut self, address: u64, size: usize, perms: u32) -> Result<(), CpuError> {
        let (address, end) = check_map_args(address, size)?;
        self.arenas.map_range(address, end, size, perms)
    }

    fn write(&mut self, address: u64, bytes: &[u8]) -> Result<(), CpuError> {
        self.arenas.write(address, bytes)
    }

    fn read(&self, address: u64, bytes: &mut [u8]) -> Result<(), CpuError> {
        self.arenas.read(address, bytes)
    }

    fn page_data_ptr(&self, page_key: u64) -> Option<*mut u8> {
        self.arenas.page_data_ptr(page_key)
    }

    fn name(&self) -> &'static str {
        "mmap"
    }
}

impl MmapArenaBackend {
    /// Lock-free host pointer for data-plane write (no arena mutation).
    #[inline]
    pub(super) fn write_ptr(&self, address: u64) -> Option<*mut u8> {
        self.arenas.write_ptr(address)
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::as_conversions, unsafe_code)]
mod tests {
    use super::super::backend::PAGE_SIZE_USIZE;
    use super::*;

    #[test]
    fn page_ptrs_are_contiguous() {
        let mut backend = MmapArenaBackend::new();
        backend.map(0x40_0000, 0x2000, 7).expect("map");
        let page0_ptr = backend.page_data_ptr_walk(0x40_0000 >> 12).expect("p0");
        let page1_ptr = backend.page_data_ptr_walk(0x40_1000 >> 12).expect("p1");
        assert_eq!(page1_ptr as usize - page0_ptr as usize, PAGE_SIZE_USIZE);
        // Write via raw page base + offset must be visible through read.
        // SAFETY: p0 is a live mapped page base; offset 0x10 in-page.
        unsafe {
            std::ptr::write(page0_ptr.add(0x10), 0xAB);
        }
        let mut byte = [0_u8; 1];
        backend.read(0x40_0010, &mut byte).expect("read");
        assert_eq!(byte[0], 0xAB);
    }
}
