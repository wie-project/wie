//! GuestMemory mapping + region registry: `map` / `map_image`,
//! `register_region` / `find_region`.

use super::{GuestMemBackend, GuestRegion, MemType, PageState, VadNode, protect};

impl super::GuestMemory {
    /// Register a named layout range; fill `host_base` when an arena covers it.
    pub(crate) fn register_region(&mut self, mut region: GuestRegion) {
        if region.host_base.is_none()
            && let Some(hb) = self.backend.arena_host_base_for_va(region.base)
        {
            region.host_base = Some(hb);
        }
        // A fixed region never goes through `VirtualAlloc`, so a fault inside
        // one has no other record of where its commit came from.
        super::va_history::record(
            super::va_history::VaOp::Register,
            region.base,
            u64::try_from(region.size).unwrap_or(u64::MAX),
            0,
            u64::from(region.host_base.is_some()),
        );
        self.regions.register(region);
    }

    /// Find the named region containing `va`.
    #[must_use]
    pub(crate) fn find_region(&self, va: u64) -> Option<&GuestRegion> {
        self.regions.find(va)
    }

    /// Map `[address, address+size)` with Unicorn-style `perms` (r/w/x).
    ///
    /// Creates host storage, marks pages **Committed**, and registers a private
    /// VAD node so free-VA search and VirtualQuery see bootstrap layout.
    pub(crate) fn map(
        &mut self,
        address: u64,
        size: usize,
        perms: crate::RwxPerms,
    ) -> Result<(), crate::CpuError> {
        self.map_with_type(address, size, perms, MemType::Private)
    }

    /// Like [`Self::map`], but register the VAD as a PE image (`MEM_IMAGE`).
    pub(crate) fn map_image(
        &mut self,
        address: u64,
        size: usize,
        perms: crate::RwxPerms,
    ) -> Result<(), crate::CpuError> {
        self.map_with_type(address, size, perms, MemType::Image)
    }

    /// [`Self::map_image`] over the first `size` bytes of `file`, which has the
    /// image as it is in memory. Its pages are shared until they are written.
    pub(crate) fn map_image_file(
        &mut self,
        address: u64,
        size: usize,
        perms: crate::RwxPerms,
        file: &std::fs::File,
    ) -> Result<(), crate::CpuError> {
        self.backend.map_file(address, size, file)?;
        // The backend finds that arena in place and keeps it.
        self.map_image(address, size, perms)
    }

    /// Whether `[first, end)` lies in one mapped PE image.
    #[must_use]
    pub(crate) fn is_image(&self, first: u64, end: u64) -> bool {
        self.vad.find(first).is_some_and(|node| {
            node.mem_type == MemType::Image && node.contains_range(first, end.saturating_sub(first))
        })
    }

    fn map_with_type(
        &mut self,
        address: u64,
        size: usize,
        perms: crate::RwxPerms,
        mem_type: MemType,
    ) -> Result<(), crate::CpuError> {
        // The arena/mmap layer below still speaks raw rwx bits.
        self.backend.map(address, size, perms.bits())?;
        let protect = protect::PageProtect::from_rwx(perms);
        self.pages
            .set_range(address, size, PageState::Committed, protect)?;
        let size_u64 = u64::try_from(size).map_err(|_| {
            crate::CpuError::Message(format!("mem_map size {size} does not fit u64"))
        })?;
        // Bootstrap maps may overlap an existing VAD only on rematch of the same
        // base (idempotent map). Skip insert if already covered by same base.
        if self.vad.find_base(address).is_none() && !self.vad.overlaps(address, size_u64) {
            self.vad.insert(VadNode {
                allocation_base: address,
                size: size_u64,
                allocation_protect: protect,
                mem_type,
                owns_host: true,
            })?;
        }
        self.bump_generation();
        // Backfill host_base for regions already registered that this map covers.
        if let Some(hb) = self.backend.arena_host_base_for_va(address) {
            self.regions.set_host_base_if_covers(address, hb);
        }
        // Optional host mprotect for uniform host frames (defense-in-depth).
        // Not undone on failure: a fresh arena's frames are at the `mmap` default
        // RW, so this call can only ever *tighten*, which is never fatal — see
        // `sync_host_protect`.
        self.sync_host_protect(address, size)?;
        Ok(())
    }
}
