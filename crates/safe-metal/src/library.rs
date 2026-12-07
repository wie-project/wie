//! Shader libraries compiled from Metal shading-language source.

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::{MTLFunction, MTLLibrary};

/// A compiled shader library.
pub struct Library {
    pub(crate) raw: Retained<ProtocolObject<dyn MTLLibrary>>,
}

/// One entry point of a [`Library`].
pub struct Function {
    pub(crate) raw: Retained<ProtocolObject<dyn MTLFunction>>,
}

impl Library {
    /// The underlying Metal object, for sibling modules.
    pub(crate) fn raw(&self) -> &ProtocolObject<dyn MTLLibrary> {
        &self.raw
    }
}

impl Function {
    /// The underlying Metal object, for sibling modules.
    pub(crate) fn raw(&self) -> &ProtocolObject<dyn MTLFunction> {
        &self.raw
    }
}
