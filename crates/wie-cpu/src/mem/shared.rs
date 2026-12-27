//! Host pages two guest address spaces can both map: a section's physical pages.
//!
//! Windows shared memory is *physical*. Every view of a section — two processes,
//! or two views in one process — is the same bytes, live, for as long as either
//! view exists. WIE's arenas are per-session `mmap`s (see [`super::arena`]), so a
//! view cannot be an `mmap` of its own: it is an arena whose `host` pointer
//! points *into* pages owned here, marked borrowed so it is never `munmap`ed,
//! `mprotect`ed or `madvise`d — those would act on the other views too.
//!
//! One `MAP_SHARED | MAP_ANON` allocation, sized to whole host pages, is what a
//! section gets. The pages are reference counted ([`std::sync::Arc`]) and shared
//! by every view, in every session, so a guest store through one view is a store
//! the other view reads back without any copy, flush or unmap. That is what
//! Chromium's ipcz `NodeLinkMemory` depends on: a Mojo memory block is an
//! anonymous pagefile-backed section, written by the browser and read by the
//! child out of the child's own view.

use std::ptr::NonNull;
use std::sync::Arc;

use crate::CpuError;

/// A host allocation whose pages guest address spaces may borrow.
///
/// Created by [`SharedPages::new`], which rounds the length up to the guest
/// allocation granularity (64 KiB, itself a whole number of host pages): a view
/// is one guest allocation, and its pages must stay whole host pages because
/// that is the granule `hv_vm_map` and `mprotect` work in.
pub struct SharedPages {
    /// Host page-aligned base of the one `mmap`.
    host: NonNull<u8>,
    /// Allocation length: the section's size rounded up to a whole host page.
    len: usize,
}

/// SAFETY: the allocation is plain anonymous memory, shared between threads by
/// design (`MAP_SHARED`); the guest reads and writes it from several host
/// threads at once through [`SharedPages::read`] / [`SharedPages::write`], which
/// copy through raw pointers rather than forming `&mut` aliases.
unsafe impl Send for SharedPages {}
/// SAFETY: as `Send` — shared access never mutates this type's fields, and the
/// bytes it names are safe for concurrent reads and non-overlapping writes.
unsafe impl Sync for SharedPages {}

impl std::fmt::Debug for SharedPages {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedPages")
            .field("host", &self.host)
            .field("len", &format_args!("{:#x}", self.len))
            .finish()
    }
}

impl Drop for SharedPages {
    fn drop(&mut self) {
        if self.len == 0 {
            return;
        }
        // SAFETY: `host`/`len` are exactly the mapping `new` created, and this
        // is the last reference to it (a view holds an `Arc` of this value).
        unsafe {
            let _ = libc::munmap(self.host.as_ptr().cast(), self.len);
        }
    }
}

impl SharedPages {
    /// Allocate `len` bytes (at least one guest allocation granule) of
    /// zero-filled pages any number of views can map.
    ///
    /// # Errors
    /// The host refused the mapping.
    pub fn new(len: usize) -> Result<Arc<Self>, CpuError> {
        let granule = usize::try_from(super::vad::GUEST_ALLOC_GRANULARITY).unwrap_or(0x1_0000);
        let len = len.max(1).next_multiple_of(granule);
        // SAFETY: an anonymous shared mapping of `len` is well-defined, and the
        // `MAP_FAILED` sentinel is checked before the pointer is kept.
        let mapped = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if mapped == libc::MAP_FAILED {
            return Err(CpuError::Message(format!(
                "shared pages: mmap {len:#x} failed"
            )));
        }
        // SAFETY: `mmap` succeeded, so the pointer is non-null.
        let host = unsafe { NonNull::new_unchecked(mapped.cast::<u8>()) };
        Ok(Arc::new(Self { host, len }))
    }

    /// Allocation length in bytes: whole allocation granules, so a view can map
    /// every page of the section it starts at.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether the allocation holds no bytes at all. Always `false` for a live
    /// object (`new` rounds up to at least one page); present because clippy
    /// pairs it with [`Self::len`].
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Host page-aligned base of the allocation.
    #[must_use]
    pub fn host(&self) -> *mut u8 {
        self.host.as_ptr()
    }

    /// Copy `len` bytes at `offset` out of the pages (short at the end).
    #[must_use]
    pub fn read(&self, offset: u64, len: u64) -> Vec<u8> {
        let Ok(start) = usize::try_from(offset) else {
            return Vec::new();
        };
        let want = usize::try_from(len).unwrap_or(usize::MAX);
        let end = start.saturating_add(want).min(self.len);
        if end <= start {
            return Vec::new();
        }
        let mut out = vec![0_u8; end - start];
        // SAFETY: `[start, end)` lies inside the live allocation, and `out` is
        // exactly that many bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(
                self.host.as_ptr().add(start),
                out.as_mut_ptr(),
                out.len(),
            );
        }
        out
    }

    /// Copy `data` to the pages at `offset`, clipped to the allocation.
    pub fn write(&self, offset: u64, data: &[u8]) {
        let Ok(start) = usize::try_from(offset) else {
            return;
        };
        let end = start.saturating_add(data.len()).min(self.len);
        if end <= start {
            return;
        }
        let Some(source) = data.get(..end - start) else {
            return;
        };
        // SAFETY: `[start, end)` lies inside the live allocation, and `source`
        // is exactly that many bytes. Another view writing the same bytes
        // concurrently is what shared memory is.
        unsafe {
            std::ptr::copy_nonoverlapping(
                source.as_ptr(),
                self.host.as_ptr().add(start),
                source.len(),
            );
        }
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    /// Two views of one allocation are one set of bytes: what one writes the
    /// other reads, with no flush in between.
    #[test]
    fn pages_are_the_same_bytes_for_every_holder() {
        let pages = SharedPages::new(0x1000).expect("shared pages");
        let second = Arc::clone(&pages);
        pages.write(0x10, b"from-parent");
        assert_eq!(second.read(0x10, 11), b"from-parent".to_vec());
        second.write(0x20, b"from-child");
        assert_eq!(pages.read(0x20, 10), b"from-child".to_vec());
        // Both views start at the same host page.
        assert_eq!(pages.host(), second.host());
    }

    /// The allocation is whole guest allocation granules, so a view can map
    /// every page it touches with one granule-sized mapping.
    #[test]
    fn the_allocation_is_whole_allocation_granules() {
        let granule = u64::try_from(super::super::vad::GUEST_ALLOC_GRANULARITY).expect("granule");
        let pages = SharedPages::new(1).expect("one byte request");
        assert_eq!(u64::try_from(pages.len()).expect("len"), granule);
        let odd =
            SharedPages::new(usize::try_from(granule + 1).expect("granule + 1")).expect("odd");
        assert_eq!(u64::try_from(odd.len()).expect("len"), 2 * granule);
    }

    /// A read or write past the end is clipped, not an error: host callers name
    /// guest byte counts, and the section's size is not the allocation's.
    #[test]
    fn copies_are_clipped_to_the_allocation() {
        let pages = SharedPages::new(0x10).expect("shared pages");
        let granule = pages.len();
        pages.write(0, &[0xAB; 64]);
        assert_eq!(pages.read(0, 4), vec![0xAB; 4]);
        // Reads stop at the allocation, however many bytes are asked for.
        assert_eq!(
            pages
                .read(0, u64::try_from(granule).expect("granule") * 4)
                .len(),
            granule
        );
        assert!(pages.read(u64::MAX, 4).is_empty());
        pages.write(u64::MAX, b"nowhere");
        assert_eq!(pages.read(0, 4), vec![0xAB; 4]);
    }
}
