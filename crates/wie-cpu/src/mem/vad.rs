//! Virtual Address Descriptor (VAD) table for VirtualAlloc/Free.
//!
//! Tracks reservation bases, sizes, and allocation protect. Per-page state lives
//! in [`super::pagemap::PageMap`]; this table answers “which allocation owns VA?”
//! and free-space search for NULL `lpAddress`.

use crate::CpuError;

/// Windows allocation granularity for reserve alignment (Learn: typically 64 KiB).
pub const GUEST_ALLOC_GRANULARITY: u64 = 0x1_0000;

/// Free-VA scan start (just above 4 GiB).
const FREE_VA_SEARCH_START: u64 = 0x0000_0001_0000_0000;
/// Free-VA scan end (below common high layout heaps).
const FREE_VA_SEARCH_END: u64 = 0x0000_7000_0000_0000;

/// `MEM_COMMIT`
pub const MEM_COMMIT: u32 = 0x1000;
/// `MEM_RESERVE`
pub const MEM_RESERVE: u32 = 0x2000;
/// `MEM_DECOMMIT`
pub const MEM_DECOMMIT: u32 = 0x4000;
/// `MEM_RELEASE`
pub const MEM_RELEASE: u32 = 0x8000;
/// `MEM_COALESCE_PLACEHOLDERS` (with `MEM_RELEASE`)
pub(super) const MEM_COALESCE_PLACEHOLDERS: u32 = 0x0000_0001;
/// `MEM_PRESERVE_PLACEHOLDER` (with `MEM_RELEASE`)
pub(super) const MEM_PRESERVE_PLACEHOLDER: u32 = 0x0000_0002;
/// `MEM_REPLACE_PLACEHOLDER` (with `MEM_RESERVE` / `MapViewOfFile3`)
pub(super) const MEM_REPLACE_PLACEHOLDER: u32 = 0x0000_4000;
/// `MEM_RESERVE_PLACEHOLDER` (with `MEM_RESERVE`)
pub(super) const MEM_RESERVE_PLACEHOLDER: u32 = 0x0004_0000;
/// `MEM_FREE` (VirtualQuery state)
pub const MEM_FREE: u32 = 0x1_0000;
/// `MEM_PRIVATE`
pub const MEM_PRIVATE: u32 = 0x2_0000;
/// `MEM_MAPPED` — a view of a section (`MapViewOfFile`).
pub const MEM_MAPPED: u32 = 0x4_0000;
/// `MEM_IMAGE`
pub const MEM_IMAGE: u32 = 0x100_0000;

/// Memory type reported in VirtualQuery / stored on the VAD node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MemType {
    /// Private committed/reserved region.
    Private,
    /// A view of a section: pages borrowed from the section's own host backing
    /// (see [`super::SharedPages`]) rather than owned by this address space.
    Mapped,
    /// PE image mapping.
    Image,
}

impl MemType {
    /// Windows `Type` field value.
    #[must_use]
    pub fn win32(self) -> u32 {
        match self {
            Self::Private => MEM_PRIVATE,
            Self::Mapped => MEM_MAPPED,
            Self::Image => MEM_IMAGE,
        }
    }
}

/// One reservation / allocation descriptor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VadNode {
    /// Allocation base (granularity-aligned for new reserves).
    pub allocation_base: u64,
    /// Reservation size in bytes (page-aligned; typically granularity-aligned).
    pub size: u64,
    /// `flProtect` at reserve / create time.
    pub allocation_protect: super::protect::PageProtect,
    /// Private vs image.
    pub mem_type: MemType,
    /// When true, `MEM_RELEASE` should drop host storage for the full span.
    pub owns_host: bool,
}

impl VadNode {
    /// Exclusive end VA.
    #[must_use]
    pub fn end(&self) -> u64 {
        self.allocation_base.saturating_add(self.size)
    }

    /// Whether `va` lies in `[base, base+size)`.
    #[must_use]
    pub fn contains(&self, va: u64) -> bool {
        va >= self.allocation_base && va < self.end()
    }

    /// Whether `[addr, addr+len)` is fully inside this node.
    #[must_use]
    pub fn contains_range(&self, addr: u64, len: u64) -> bool {
        if len == 0 {
            return self.contains(addr);
        }
        let Some(end) = addr.checked_add(len) else {
            return false;
        };
        addr >= self.allocation_base && end <= self.end()
    }
}

/// Sorted VAD list (few dozen entries; linear scan is fine).
#[derive(Debug, Clone, Default)]
pub struct VadTable {
    nodes: Vec<VadNode>,
}

impl VadTable {
    /// Empty table.
    #[must_use]
    pub fn new() -> Self {
        Self { nodes: Vec::new() }
    }

    /// All nodes in registration order.
    pub fn iter(&self) -> impl Iterator<Item = &VadNode> {
        self.nodes.iter()
    }

    /// Number of allocations.
    #[must_use]
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Whether empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Node whose range contains `va`.
    #[must_use]
    pub fn find(&self, va: u64) -> Option<&VadNode> {
        self.nodes.iter().find(|n| n.contains(va))
    }

    /// Node with exact `allocation_base`.
    #[must_use]
    pub fn find_base(&self, allocation_base: u64) -> Option<&VadNode> {
        self.nodes
            .iter()
            .find(|n| n.allocation_base == allocation_base)
    }

    /// Insert a new node; fails if it overlaps any existing node.
    pub fn insert(&mut self, node: VadNode) -> Result<(), CpuError> {
        if node.size == 0 {
            return Err(CpuError::Message("VAD size 0".into()));
        }
        let base = node.allocation_base;
        let end = node.end();
        for n in &self.nodes {
            if n.allocation_base < end && n.end() > base {
                return Err(CpuError::Message(format!(
                    "win32({ERROR_INVALID_ADDRESS}): VAD overlap at {base:#x}"
                )));
            }
        }
        let pos = self
            .nodes
            .iter()
            .position(|n| n.allocation_base > base)
            .unwrap_or(self.nodes.len());
        self.nodes.insert(pos, node);
        Ok(())
    }

    /// Remove node by allocation base; returns the removed node.
    pub fn remove_base(&mut self, allocation_base: u64) -> Option<VadNode> {
        let node_index = self
            .nodes
            .iter()
            .position(|n| n.allocation_base == allocation_base)?;
        Some(self.nodes.remove(node_index))
    }

    /// True if `[base, base+size)` overlaps any VAD.
    #[must_use]
    pub fn overlaps(&self, base: u64, size: u64) -> bool {
        let end = base.saturating_add(size);
        self.nodes
            .iter()
            .any(|n| n.allocation_base < end && n.end() > base)
    }

    /// Find a free hole of `size` bytes (already granularity-aligned), scanning
    /// upward from a high user-space band.
    ///
    /// `first_busy_run` reports the first page range the caller knows to be busy
    /// inside `[start_page, end_page)`, as that run's half-open page range, and
    /// covers what this table cannot see: a page mapped by the bootstrap
    /// `mem_map` has no VAD behind it.
    ///
    /// Both blockers answer with the end of the blockage, so the scan jumps past
    /// a reserve wholesale. The old form asked only "is this page busy" and
    /// page-walked the whole requested span at every 64 KiB step, which made a
    /// NULL `VirtualAlloc` quadratic in its size: a 1 GiB probe re-walked 262 144
    /// pages per granularity step, and a fragmented heap walked the same span
    /// thousands of times.
    pub fn find_free_region(
        &self,
        size: u64,
        first_busy_run: &dyn Fn(u64, u64) -> Option<(u64, u64)>,
    ) -> Option<u64> {
        self.find_free_region_with_requirements(size, 0, 0, GUEST_ALLOC_GRANULARITY, first_busy_run)
    }

    /// Find a free guest VA span satisfying optional `MEM_ADDRESS_REQUIREMENTS`
    /// (`lowest`, `highest`, and power-of-two `alignment`).
    pub fn find_free_region_with_requirements(
        &self,
        size: u64,
        lowest: u64,
        highest: u64,
        alignment: u64,
        first_busy_run: &dyn Fn(u64, u64) -> Option<(u64, u64)>,
    ) -> Option<u64> {
        if size == 0 || !size.is_multiple_of(GUEST_ALLOC_GRANULARITY) {
            return None;
        }
        let align = if alignment == 0 {
            GUEST_ALLOC_GRANULARITY
        } else if alignment.is_power_of_two() {
            alignment.max(GUEST_ALLOC_GRANULARITY)
        } else {
            return None;
        };
        let search_start = align_up(lowest.max(FREE_VA_SEARCH_START), align);
        let search_end = if highest != 0 {
            highest.saturating_add(1).min(FREE_VA_SEARCH_END)
        } else {
            FREE_VA_SEARCH_END
        };
        if search_start == 0 || search_start >= search_end {
            return None;
        }
        let mut addr = search_start;
        while addr.checked_add(size).is_some_and(|end| end <= search_end) {
            let end = addr.saturating_add(size);
            let vad_jump = self
                .blocking_vad(addr, end)
                .map(|node| align_up(node.end(), align));
            let page_jump = first_busy_run(
                addr >> super::backend::PAGE_SHIFT,
                end >> super::backend::PAGE_SHIFT,
            )
            .map(|(_, busy_end)| align_up(busy_end << super::backend::PAGE_SHIFT, align));
            let blocker = match (vad_jump, page_jump) {
                (Some(vad_end), Some(page_end)) => Some(vad_end.max(page_end)),
                (Some(one), None) | (None, Some(one)) => Some(one),
                (None, None) => None,
            };
            let Some(next) = blocker else {
                return Some(addr);
            };
            let stepped = next.max(addr.saturating_add(align));
            if stepped <= addr {
                return None;
            }
            addr = stepped;
        }
        None
    }

    /// First VAD overlapping `[base, end)`.
    ///
    /// Binary search, not a scan: nodes are sorted and non-overlapping, so their
    /// exclusive ends are increasing too and the first node ending past `base` is
    /// the only one that can overlap.
    fn blocking_vad(&self, base: u64, end: u64) -> Option<&VadNode> {
        let index = self.nodes.partition_point(|node| node.end() <= base);
        self.nodes
            .get(index)
            .filter(|node| node.allocation_base < end)
    }
}

/// Round `x` down to multiple of `gran`.
#[must_use]
pub fn align_down(value: u64, granularity: u64) -> u64 {
    if granularity == 0 {
        return value;
    }
    value / granularity * granularity
}

/// Round `x` up to multiple of `gran` (saturating).
#[must_use]
pub fn align_up(value: u64, granularity: u64) -> u64 {
    if granularity == 0 {
        return value;
    }
    let rem = value % granularity;
    if rem == 0 {
        value
    } else {
        value.saturating_add(granularity.saturating_sub(rem))
    }
}

/// Win32 `ERROR_INVALID_ADDRESS`
pub const ERROR_INVALID_ADDRESS: u32 = 487;
/// Win32 `ERROR_INVALID_PARAMETER`
pub const ERROR_INVALID_PARAMETER: u32 = 87;
/// Win32 `ERROR_MAPPED_ALIGNMENT`
pub(super) const ERROR_MAPPED_ALIGNMENT: u32 = 1132;
/// Win32 `ERROR_NOT_ENOUGH_MEMORY`
pub const ERROR_NOT_ENOUGH_MEMORY: u32 = 8;

/// Build a `CpuError` carrying a Win32 code in the typed [`CpuError::Win32`] form.
#[must_use]
pub(crate) fn va_error(win32: u32, msg: &'static str) -> CpuError {
    CpuError::Win32(win32, msg)
}

/// Extract the Win32 code from a [`CpuError`], if present.
///
/// Fast path for the typed [`CpuError::Win32`] variant; falls back to parsing
/// the legacy `win32(N):` string prefix for [`CpuError::Message`].
#[must_use]
pub fn win32_from_cpu_error(err: &CpuError) -> Option<u32> {
    match err {
        CpuError::Win32(code, _) => Some(*code),
        other => {
            let rendered = other.to_string();
            let after_prefix = rendered.strip_prefix("win32(")?;
            let (digits, _) = after_prefix.split_once(')')?;
            digits.parse().ok()
        }
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn insert_and_find() {
        let mut table = VadTable::new();
        table
            .insert(VadNode {
                allocation_base: 0x1_0000,
                size: 0x1_0000,
                allocation_protect: crate::mem::protect::PageProtect::ReadWrite,
                mem_type: MemType::Private,
                owns_host: true,
            })
            .expect("insert");
        assert!(table.find(0x1_0800).is_some());
        assert!(table.find(0x2_0000).is_none());
    }

    #[test]
    fn overlap_rejected() {
        let mut table = VadTable::new();
        table
            .insert(VadNode {
                allocation_base: 0x1_0000,
                size: 0x2_0000,
                allocation_protect: crate::mem::protect::PageProtect::ReadWrite,
                mem_type: MemType::Private,
                owns_host: true,
            })
            .expect("a");
        assert!(
            table
                .insert(VadNode {
                    allocation_base: 0x2_0000,
                    size: 0x1_0000,
                    allocation_protect: crate::mem::protect::PageProtect::ReadWrite,
                    mem_type: MemType::Private,
                    owns_host: true,
                })
                .is_err()
        );
    }

    #[test]
    fn align_helpers() {
        assert_eq!(align_down(0x12345, 0x10000), 0x10000);
        assert_eq!(align_up(0x10001, 0x10000), 0x20000);
        assert_eq!(align_up(0x10000, 0x10000), 0x10000);
    }

    #[test]
    fn find_free_skips_busy() {
        let mut table = VadTable::new();
        table
            .insert(VadNode {
                allocation_base: 0x0000_0001_0000_0000,
                size: 0x1_0000,
                allocation_protect: crate::mem::protect::PageProtect::ReadWrite,
                mem_type: MemType::Private,
                owns_host: true,
            })
            .expect("insert");
        let hole = table
            .find_free_region(0x1_0000, &|_, _| None)
            .expect("hole");
        assert!(hole >= 0x0000_0001_0001_0000);
    }

    fn private_node(allocation_base: u64, size: u64) -> VadNode {
        VadNode {
            allocation_base,
            size,
            allocation_protect: crate::mem::protect::PageProtect::ReadWrite,
            mem_type: MemType::Private,
            owns_host: true,
        }
    }

    /// The scan must clear both kinds of blockage — a reservation in this table
    /// and a mapped page with no VAD behind it (the bootstrap `mem_map`) — and
    /// must land on the first hole that clears both, not on the first page that
    /// happens to be free.
    #[test]
    fn find_free_region_steps_over_fragmented_reservations_and_untracked_pages() {
        let mut table = VadTable::new();
        let mut pages = crate::mem::pagemap::PageMap::new();
        // Three 64 KiB reservations, every other 64 KiB, from the scan start.
        for step in 0..3_u64 {
            let base = FREE_VA_SEARCH_START + step * 0x2_0000;
            table.insert(private_node(base, 0x1_0000)).expect("insert");
            pages
                .set_range(
                    base,
                    0x1_0000,
                    crate::mem::pagemap::PageState::Reserved,
                    crate::mem::protect::PageProtect::NoAccess,
                )
                .expect("reserve");
        }
        // Busy with no VAD: the 64 KiB hole at +0x1_0000 has its first page
        // taken, so the answer has to be the next whole hole, at +0x3_0000.
        pages
            .set_range(
                FREE_VA_SEARCH_START + 0x1_0000,
                0x1000,
                crate::mem::pagemap::PageState::Committed,
                crate::mem::protect::PageProtect::ReadWrite,
            )
            .expect("untracked busy page");

        let hole = table
            .find_free_region(0x1_0000, &|start, end| pages.first_run_in(start, end))
            .expect("hole");
        assert_eq!(hole, FREE_VA_SEARCH_START + 0x3_0000);
    }

    /// A big request must not page-walk its own span at every step. `probes`
    /// counts candidate spans, not pages: the old form walked `size / 4 KiB`
    /// pages per 64 KiB probe, so a 1 GiB `VirtualAlloc(NULL, …)` was quadratic
    /// and this bound is what pins the jump-past-the-blockage shape.
    #[test]
    fn a_large_request_is_answered_in_a_handful_of_probes() {
        let table = VadTable::new();
        let mut pages = crate::mem::pagemap::PageMap::new();
        // One busy page in each of the first four 1 GiB bands.
        for band in 0..4_u64 {
            pages
                .set_range(
                    FREE_VA_SEARCH_START + band * 0x4000_0000 + 0x10_0000,
                    0x1000,
                    crate::mem::pagemap::PageState::Committed,
                    crate::mem::protect::PageProtect::ReadWrite,
                )
                .expect("busy page");
        }
        let probes = std::cell::Cell::new(0_u32);
        let hole = table
            .find_free_region(0x4000_0000, &|start, end| {
                probes.set(probes.get() + 1);
                pages.first_run_in(start, end)
            })
            .expect("hole");
        assert_eq!(hole, FREE_VA_SEARCH_START + 0xC011_0000);
        assert!(
            probes.get() <= 6,
            "{} probes for a 1 GiB request: the scan is walking its span again",
            probes.get()
        );
    }
}
