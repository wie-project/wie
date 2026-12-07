//! Command queues, command buffers and frame pacing.

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::{MTLCommandBuffer, MTLCommandQueue};

/// A serial queue of command buffers for one device.
pub struct CommandQueue {
    pub(crate) raw: Retained<ProtocolObject<dyn MTLCommandQueue>>,
}

/// One batch of GPU work. Encoders are created from it; it is submitted with
/// `commit`.
pub struct CommandBuffer {
    pub(crate) raw: Retained<ProtocolObject<dyn MTLCommandBuffer>>,
}

/// Bounds how many frames the CPU may record ahead of the GPU, so CPU-visible
/// memory a frame wrote is not rewritten while the GPU still reads it.
pub struct FramesInFlight {}

impl CommandQueue {
    /// The underlying Metal object, for sibling modules.
    pub(crate) fn raw(&self) -> &ProtocolObject<dyn MTLCommandQueue> {
        &self.raw
    }
}

impl CommandBuffer {
    /// The underlying Metal object, for sibling modules.
    pub(crate) fn raw(&self) -> &ProtocolObject<dyn MTLCommandBuffer> {
        &self.raw
    }
}
