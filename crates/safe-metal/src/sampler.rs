//! A texture sampler state.

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::MTLSamplerState;

/// A texture sampler state.
pub struct SamplerState {
    pub(crate) raw: Retained<ProtocolObject<dyn MTLSamplerState>>,
}

impl SamplerState {
    /// The underlying Metal object, for sibling modules.
    pub(crate) fn raw(&self) -> &ProtocolObject<dyn MTLSamplerState> {
        &self.raw
    }
}
