//! Metal 4 command queues, command allocators, and command buffers
//! (`MTL4CommandQueue`, `MTL4CommandAllocator`, `MTL4CommandBuffer`).
//!
//! Every constructor checks [`Device::supports_metal4`] first so running on
//! macOS versions or GPUs without Metal 4 returns [`Error::Unsupported`]
//! instead of invoking an unavailable Objective-C selector.

use std::ptr::NonNull;

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::{MTL4CommandAllocator, MTL4CommandBuffer, MTL4CommandQueue, MTLDevice};

use crate::device::Device;
use crate::error::{Error, Result};

/// A Metal 4 command queue (`MTL4CommandQueue`).
pub struct Metal4CommandQueue {
    raw: Retained<ProtocolObject<dyn MTL4CommandQueue>>,
}

#[expect(
    unsafe_code,
    reason = "MTL4CommandQueue is documented thread-safe by Apple"
)]
// SAFETY: Metal command queues are safe to share across threads.
unsafe impl Send for Metal4CommandQueue {}

#[expect(
    unsafe_code,
    reason = "MTL4CommandQueue is documented thread-safe by Apple"
)]
// SAFETY: as above.
unsafe impl Sync for Metal4CommandQueue {}

/// A reusable Metal 4 command allocator (`MTL4CommandAllocator`).
pub struct Metal4CommandAllocator {
    raw: Retained<ProtocolObject<dyn MTL4CommandAllocator>>,
}

/// A Metal 4 command buffer (`MTL4CommandBuffer`).
pub struct Metal4CommandBuffer {
    raw: Retained<ProtocolObject<dyn MTL4CommandBuffer>>,
}

impl Metal4CommandQueue {
    /// Create a Metal 4 command queue on `device`.
    ///
    /// # Errors
    ///
    /// - [`Error::Unsupported`] when `device` does not support Metal 4.
    /// - [`Error::Creation`] if Metal refuses queue creation.
    pub fn new(device: &Device) -> Result<Self> {
        if !device.supports_metal4() {
            return Err(Error::Unsupported("Metal 4"));
        }
        let raw = device
            .raw()
            .newMTL4CommandQueue()
            .ok_or(Error::Creation("Metal 4 command queue"))?;
        Ok(Self { raw })
    }

    /// Commit a batch of ended [`Metal4CommandBuffer`]s to this queue.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when `buffers` is empty.
    pub fn commit(&self, buffers: &[&Metal4CommandBuffer]) -> Result<()> {
        if buffers.is_empty() {
            return Err(Error::InvalidArgument(
                "Metal 4 commit requires at least one command buffer",
            ));
        }
        let mut ptrs: Vec<NonNull<ProtocolObject<dyn MTL4CommandBuffer>>> =
            buffers.iter().map(|b| NonNull::from(&*b.raw)).collect();
        let array_ptr = NonNull::new(ptrs.as_mut_ptr())
            .ok_or(Error::InvalidArgument("empty Metal 4 buffer list"))?;
        #[expect(
            unsafe_code,
            reason = "ptrs holds valid NonNull pointers for buffers.len() retained MTL4CommandBuffers"
        )]
        // SAFETY: `array_ptr` points to `ptrs.len()` valid `MTL4CommandBuffer` pointers
        // alive for the duration of `commit:count:`.
        unsafe {
            self.raw.commit_count(array_ptr, ptrs.len());
        }
        Ok(())
    }
}

impl Metal4CommandAllocator {
    /// Create a Metal 4 command allocator on `device`.
    ///
    /// # Errors
    ///
    /// - [`Error::Unsupported`] when `device` does not support Metal 4.
    /// - [`Error::Creation`] if Metal refuses allocator creation.
    pub fn new(device: &Device) -> Result<Self> {
        if !device.supports_metal4() {
            return Err(Error::Unsupported("Metal 4"));
        }
        let raw = device
            .raw()
            .newCommandAllocator()
            .ok_or(Error::Creation("Metal 4 command allocator"))?;
        Ok(Self { raw })
    }

    /// Bytes currently allocated by this command allocator.
    #[must_use]
    pub fn allocated_size(&self) -> u64 {
        self.raw.allocatedSize()
    }

    /// Reset the allocator so its backing memory can be reused for the next frame.
    pub fn reset(&mut self) {
        self.raw.reset();
    }
}

impl Metal4CommandBuffer {
    /// Create a reusable Metal 4 command buffer on `device`.
    ///
    /// # Errors
    ///
    /// - [`Error::Unsupported`] when `device` does not support Metal 4.
    /// - [`Error::Creation`] if Metal refuses buffer creation.
    pub fn new(device: &Device) -> Result<Self> {
        if !device.supports_metal4() {
            return Err(Error::Unsupported("Metal 4"));
        }
        let raw = device
            .raw()
            .newCommandBuffer()
            .ok_or(Error::Creation("Metal 4 command buffer"))?;
        Ok(Self { raw })
    }

    /// Begin recording commands backed by `allocator`.
    pub fn begin(&mut self, allocator: &Metal4CommandAllocator) {
        self.raw.beginCommandBufferWithAllocator(&allocator.raw);
    }

    /// End recording commands on this buffer.
    pub fn end(&mut self) {
        self.raw.endCommandBuffer();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::GpuFamily;

    #[test]
    fn metal4_probe_matches_gpu_family() {
        let Ok(device) = Device::system_default() else {
            return;
        };
        assert_eq!(
            device.supports_metal4(),
            device.supports_family(GpuFamily::Metal4)
        );
        if device.supports_metal4() {
            let queue = Metal4CommandQueue::new(&device).expect("mtl4 queue");
            let mut alloc = Metal4CommandAllocator::new(&device).expect("mtl4 alloc");
            let mut cmd = Metal4CommandBuffer::new(&device).expect("mtl4 cmd");
            cmd.begin(&alloc);
            cmd.end();
            queue.commit(&[&cmd]).expect("commit");
            alloc.reset();
        } else {
            assert!(matches!(
                Metal4CommandQueue::new(&device),
                Err(Error::Unsupported(_))
            ));
        }
    }
}
