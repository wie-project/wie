//! GPU memory heaps (`MTLHeap`) for sub-allocating buffers and textures.

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_foundation::NSString;
use objc2_metal::{MTLDevice, MTLHeap, MTLHeapDescriptor, MTLHeapType, MTLStorageMode};

use crate::buffer::{Buffer, StorageMode};
use crate::device::Device;
use crate::error::{Error, Result};
use crate::texture::{Texture, TextureDescriptor};

/// Allocation strategy for a [`Heap`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HeapType {
    /// Metal manages sub-allocation offsets automatically (`MTLHeapTypeAutomatic`).
    Automatic,
    /// Caller supplies explicit offsets for placement (`MTLHeapTypePlacement`).
    Placement,
}

impl HeapType {
    const fn to_mtl(self) -> MTLHeapType {
        match self {
            Self::Automatic => MTLHeapType::Automatic,
            Self::Placement => MTLHeapType::Placement,
        }
    }
}

/// Configuration for [`Heap::new`].
#[derive(Debug, Clone)]
pub struct HeapDescriptor {
    /// Total heap size in bytes (must be non-zero).
    pub size: u64,
    /// Storage mode (`Shared` or `Private`).
    pub storage: StorageMode,
    /// Automatic vs. explicit placement heap.
    pub heap_type: HeapType,
    /// Optional debug label.
    pub label: Option<String>,
}

/// A Metal GPU memory heap (`MTLHeap`).
pub struct Heap {
    raw: Retained<ProtocolObject<dyn MTLHeap>>,
    size: u64,
    heap_type: HeapType,
}

#[expect(
    unsafe_code,
    reason = "MTLHeap is documented thread-safe by Apple for sub-allocations"
)]
// SAFETY: Apple's Metal documentation specifies that `MTLHeap` resource
// creation and queries are safe from multiple threads.
unsafe impl Send for Heap {}

#[expect(
    unsafe_code,
    reason = "MTLHeap is documented thread-safe by Apple for sub-allocations"
)]
// SAFETY: as above.
unsafe impl Sync for Heap {}

impl Heap {
    /// Create a new Metal heap on `device`.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] if `desc.size == 0` or exceeds `usize`.
    /// - [`Error::Creation`] if Metal refuses the allocation.
    pub fn new(device: &Device, desc: &HeapDescriptor) -> Result<Self> {
        if desc.size == 0 {
            return Err(Error::InvalidArgument("heap size must be non-zero"));
        }
        let size_usize = usize::try_from(desc.size)
            .map_err(|_| Error::InvalidArgument("heap size exceeds usize"))?;
        let mtl_desc = MTLHeapDescriptor::new();
        mtl_desc.setSize(size_usize);
        mtl_desc.setStorageMode(match desc.storage {
            StorageMode::Shared => MTLStorageMode::Shared,
            StorageMode::Private => MTLStorageMode::Private,
        });
        mtl_desc.setType(desc.heap_type.to_mtl());
        let raw = device
            .raw()
            .newHeapWithDescriptor(&mtl_desc)
            .ok_or(Error::Creation("heap"))?;
        if let Some(label) = &desc.label {
            raw.setLabel(Some(&NSString::from_str(label)));
        }
        Ok(Self {
            raw,
            size: desc.size,
            heap_type: desc.heap_type,
        })
    }

    /// Configured size of the heap, in bytes.
    #[must_use]
    pub const fn size(&self) -> u64 {
        self.size
    }

    /// Bytes currently used by live sub-allocations.
    #[must_use]
    /// The underlying Metal object, for sibling modules.
    pub(crate) fn raw(&self) -> &ProtocolObject<dyn MTLHeap> {
        &self.raw
    }

    pub fn used_size(&self) -> u64 {
        u64::try_from(self.raw.usedSize()).unwrap_or(u64::MAX)
    }

    /// Physical bytes currently allocated by Metal for this heap.
    #[must_use]
    pub fn current_allocated_size(&self) -> u64 {
        u64::try_from(self.raw.currentAllocatedSize()).unwrap_or(u64::MAX)
    }

    /// Largest single sub-allocation that fits at `alignment`.
    #[must_use]
    pub fn max_available_size(&self, alignment: u64) -> u64 {
        let align = usize::try_from(alignment).unwrap_or(usize::MAX);
        u64::try_from(self.raw.maxAvailableSizeWithAlignment(align)).unwrap_or(u64::MAX)
    }

    /// Sub-allocate a [`Buffer`] from an automatic heap.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] if `len == 0` or `len > self.size`.
    /// - [`Error::Creation`] if the heap has insufficient space.
    pub fn new_buffer(&self, len: u64, storage: StorageMode) -> Result<Buffer> {
        if len == 0 || len > self.size {
            return Err(Error::InvalidArgument(
                "heap buffer length must be in 1..=heap.size()",
            ));
        }
        let len_usize = usize::try_from(len)
            .map_err(|_| Error::InvalidArgument("buffer length exceeds usize"))?;
        let raw = self
            .raw
            .newBufferWithLength_options(len_usize, storage.to_resource_options())
            .ok_or(Error::Creation("heap buffer"))?;
        Ok(Buffer::from_raw(raw, len))
    }

    /// Place a [`Buffer`] at an explicit `offset` inside a [`HeapType::Placement`] heap.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] if the heap is not `Placement` or `len == 0`.
    /// - [`Error::OutOfBounds`] if `offset + len > self.size`.
    pub fn new_buffer_at_offset(
        &self,
        len: u64,
        storage: StorageMode,
        offset: u64,
    ) -> Result<Buffer> {
        if self.heap_type != HeapType::Placement {
            return Err(Error::InvalidArgument(
                "new_buffer_at_offset requires HeapType::Placement",
            ));
        }
        if len == 0 {
            return Err(Error::InvalidArgument(
                "heap buffer length must be non-zero",
            ));
        }
        let end = offset.checked_add(len).ok_or(Error::OutOfBounds {
            what: "placement heap buffer",
            start: offset,
            len,
            limit: self.size,
        })?;
        if end > self.size {
            return Err(Error::OutOfBounds {
                what: "placement heap buffer",
                start: offset,
                len,
                limit: self.size,
            });
        }
        let len_usize = usize::try_from(len)
            .map_err(|_| Error::InvalidArgument("buffer length exceeds usize"))?;
        let off_usize =
            usize::try_from(offset).map_err(|_| Error::InvalidArgument("offset exceeds usize"))?;
        #[expect(
            unsafe_code,
            reason = "heap_type == Placement and offset + len <= heap.size() verified above"
        )]
        // SAFETY: `offset + len <= self.size` and heap was created with `MTLHeapTypePlacement`.
        let raw = unsafe {
            self.raw.newBufferWithLength_options_offset(
                len_usize,
                storage.to_resource_options(),
                off_usize,
            )
        }
        .ok_or(Error::Creation("placement heap buffer"))?;
        Ok(Buffer::from_raw(raw, len))
    }

    /// Sub-allocate a [`Texture`] from this heap.
    ///
    /// # Errors
    ///
    /// [`Error::Creation`] if the heap cannot satisfy the descriptor.
    pub fn new_texture(&self, desc: &TextureDescriptor) -> Result<Texture> {
        let mtl_desc = Texture::build_mtl_descriptor(desc)?;
        let raw = self
            .raw
            .newTextureWithDescriptor(&mtl_desc)
            .ok_or(Error::Creation("heap texture"))?;
        Ok(Texture::wrap(raw, desc))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heap_suballocates_shared_buffer() {
        let Ok(device) = Device::system_default() else {
            return;
        };
        let heap = Heap::new(
            &device,
            &HeapDescriptor {
                size: 1024 * 1024,
                storage: StorageMode::Shared,
                heap_type: HeapType::Automatic,
                label: Some("test-heap".to_owned()),
            },
        )
        .expect("heap");
        let buf = heap.new_buffer(4096, StorageMode::Shared).expect("buf");
        buf.write(0, b"hello-heap").expect("write");
        let mut readback = [0u8; 10];
        buf.read(0, &mut readback).expect("read");
        assert_eq!(&readback, b"hello-heap");
        assert!(heap.used_size() >= 4096);
    }
}
