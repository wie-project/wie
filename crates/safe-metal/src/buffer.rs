//! A GPU buffer.

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::MTLBuffer;

/// A GPU buffer.
pub struct Buffer {
    pub(crate) raw: Retained<ProtocolObject<dyn MTLBuffer>>,
    /// Length in bytes, cached so bounds checks need no Metal call.
    pub(crate) len: u64,
}

impl Buffer {
    /// The underlying Metal object, for sibling modules.
    pub(crate) fn raw(&self) -> &ProtocolObject<dyn MTLBuffer> {
        &self.raw
    }

    /// Length in bytes.
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Whether the buffer has zero length.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}
