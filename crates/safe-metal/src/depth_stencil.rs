//! A depth/stencil test state.

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::MTLDepthStencilState;

/// A depth/stencil test state.
pub struct DepthStencilState {
    pub(crate) raw: Retained<ProtocolObject<dyn MTLDepthStencilState>>,
}

impl DepthStencilState {
    /// The underlying Metal object, for sibling modules.
    pub(crate) fn raw(&self) -> &ProtocolObject<dyn MTLDepthStencilState> {
        &self.raw
    }
}
