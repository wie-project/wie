//! The GPU device.

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::MTLDevice;

use crate::error::{Error, Result};

/// A Metal GPU device. Cheap to clone (reference counted).
#[derive(Clone)]
pub struct Device {
    raw: Retained<ProtocolObject<dyn MTLDevice>>,
}

impl Device {
    /// The system's default device, or [`Error::NoDevice`] when Metal has none.
    pub fn system_default() -> Result<Self> {
        objc2_metal::MTLCreateSystemDefaultDevice()
            .map(|raw| Self { raw })
            .ok_or(Error::NoDevice)
    }

    /// The underlying Metal object, for sibling modules.
    pub(crate) fn raw(&self) -> &ProtocolObject<dyn MTLDevice> {
        &self.raw
    }
}

impl std::fmt::Debug for Device {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Device").finish_non_exhaustive()
    }
}
