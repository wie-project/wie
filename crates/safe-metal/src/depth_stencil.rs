//! A depth/stencil test state.

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::{
    MTLCompareFunction, MTLDepthStencilDescriptor, MTLDepthStencilState, MTLDevice,
    MTLStencilDescriptor, MTLStencilOperation,
};

use crate::device::Device;
use crate::error::{Error, Result};

/// A depth/stencil test state.
pub struct DepthStencilState {
    pub(crate) raw: Retained<ProtocolObject<dyn MTLDepthStencilState>>,
}

#[expect(
    unsafe_code,
    reason = "Metal objects' documented thread safety is a claim from Apple, not from the compiler"
)]
// SAFETY: `DepthStencilState` is documented as safe to use from multiple threads (Apple's
// Metal *Threading* guidance: only an encoder belongs to the thread recording
// it). The wrapper owns one immutable retained reference and no interior
// mutability, so both moving it across threads and sharing `&self` are
// race-free. What is not granted is concurrent *recording*: the encoder that
// uses it is single-threaded by construction.
unsafe impl Send for DepthStencilState {}

#[expect(
    unsafe_code,
    reason = "Metal objects' documented thread safety is a claim from Apple, not from the compiler"
)]
// SAFETY: as above — every public method takes `&self` and reads immutable
// state; no method mutates through a shared borrow.
unsafe impl Sync for DepthStencilState {}

impl DepthStencilState {
    /// The underlying Metal object, for sibling modules.
    pub(crate) fn raw(&self) -> &ProtocolObject<dyn MTLDepthStencilState> {
        &self.raw
    }

    /// Create the state object for `descriptor` on `device`.
    ///
    /// Every field is an enum with a Metal counterpart, so there is nothing to
    /// validate on the CPU: a failure here is Metal refusing the combination.
    pub fn new(device: &Device, descriptor: &DepthStencilDescriptor) -> Result<Self> {
        let mtl = descriptor.to_mtl();
        device
            .raw()
            .newDepthStencilStateWithDescriptor(&mtl)
            .map(|raw| Self { raw })
            .ok_or(Error::Creation("depth/stencil state"))
    }
}

impl std::fmt::Debug for DepthStencilState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DepthStencilState").finish_non_exhaustive()
    }
}

/// How a new sample is compared with the value already in the depth or stencil
/// buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum CompareFunction {
    /// Fail every comparison.
    Never,
    /// Pass when the new value is below the stored one.
    Less,
    /// Pass on equality.
    Equal,
    /// Pass on equality or below.
    LessEqual,
    /// Pass when the new value is above the stored one.
    Greater,
    /// Pass on inequality.
    NotEqual,
    /// Pass on equality or above.
    GreaterEqual,
    /// Pass everything, Metal's default.
    #[default]
    Always,
}

impl CompareFunction {
    /// The matching Metal compare function.
    pub(crate) fn to_mtl(self) -> MTLCompareFunction {
        match self {
            Self::Never => MTLCompareFunction::Never,
            Self::Less => MTLCompareFunction::Less,
            Self::Equal => MTLCompareFunction::Equal,
            Self::LessEqual => MTLCompareFunction::LessEqual,
            Self::Greater => MTLCompareFunction::Greater,
            Self::NotEqual => MTLCompareFunction::NotEqual,
            Self::GreaterEqual => MTLCompareFunction::GreaterEqual,
            Self::Always => MTLCompareFunction::Always,
        }
    }
}

/// What happens to the stencil buffer for one outcome of the tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum StencilOp {
    /// Leave the value alone, Metal's default.
    #[default]
    Keep,
    /// Set it to zero.
    Zero,
    /// Replace it with the reference value.
    Replace,
    /// Add one, stopping at the largest value.
    IncrementClamp,
    /// Subtract one, stopping at zero.
    DecrementClamp,
    /// Flip every bit.
    Invert,
    /// Add one, wrapping to zero.
    IncrementWrap,
    /// Subtract one, wrapping to the largest value.
    DecrementWrap,
}

impl StencilOp {
    /// The matching Metal stencil operation.
    pub(crate) fn to_mtl(self) -> MTLStencilOperation {
        match self {
            Self::Keep => MTLStencilOperation::Keep,
            Self::Zero => MTLStencilOperation::Zero,
            Self::Replace => MTLStencilOperation::Replace,
            Self::IncrementClamp => MTLStencilOperation::IncrementClamp,
            Self::DecrementClamp => MTLStencilOperation::DecrementClamp,
            Self::Invert => MTLStencilOperation::Invert,
            Self::IncrementWrap => MTLStencilOperation::IncrementWrap,
            Self::DecrementWrap => MTLStencilOperation::DecrementWrap,
        }
    }
}

/// The stencil test and update for one facing of a triangle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StencilDescriptor {
    /// How the reference value is compared with the stored one.
    pub compare: CompareFunction,
    /// Update when the stencil test fails.
    pub stencil_fail: StencilOp,
    /// Update when the stencil test passes and the depth test fails.
    pub depth_fail: StencilOp,
    /// Update when both tests pass.
    pub depth_stencil_pass: StencilOp,
    /// Bits of the stored value the test reads: all 8 by default.
    pub read_mask: u32,
    /// Bits of the stored value an update writes: all 8 by default.
    pub write_mask: u32,
}

impl Default for StencilDescriptor {
    /// Metal's defaults: compare always, keep on every outcome, all bits.
    fn default() -> Self {
        Self {
            compare: CompareFunction::Always,
            stencil_fail: StencilOp::Keep,
            depth_fail: StencilOp::Keep,
            depth_stencil_pass: StencilOp::Keep,
            read_mask: 0xff,
            write_mask: 0xff,
        }
    }
}

impl StencilDescriptor {
    /// Metal's defaults: compare always, keep on every outcome, all bits.
    pub fn new() -> Self {
        Self::default()
    }
}

/// The depth and stencil tests a draw runs, front and back separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DepthStencilDescriptor {
    depth_compare: CompareFunction,
    depth_write_enabled: bool,
    front: Option<StencilDescriptor>,
    back: Option<StencilDescriptor>,
}

impl Default for DepthStencilDescriptor {
    /// Metal's defaults: depth always passes, nothing is written, no stencil.
    fn default() -> Self {
        Self {
            depth_compare: CompareFunction::Always,
            depth_write_enabled: false,
            front: None,
            back: None,
        }
    }
}

impl DepthStencilDescriptor {
    /// Metal's defaults: depth always passes, nothing is written, no stencil.
    pub fn new() -> Self {
        Self::default()
    }

    /// How a sample is compared with the stored depth.
    pub fn with_depth_compare(mut self, compare: CompareFunction) -> Self {
        self.depth_compare = compare;
        self
    }

    /// Whether a passing sample overwrites the stored depth.
    pub fn with_depth_write(mut self, enabled: bool) -> Self {
        self.depth_write_enabled = enabled;
        self
    }

    /// The stencil test for front-facing triangles.
    pub fn with_front_stencil(mut self, stencil: StencilDescriptor) -> Self {
        self.front = Some(stencil);
        self
    }

    /// The stencil test for back-facing triangles.
    pub fn with_back_stencil(mut self, stencil: StencilDescriptor) -> Self {
        self.back = Some(stencil);
        self
    }

    /// The depth comparison this descriptor asks for.
    pub fn depth_compare(&self) -> CompareFunction {
        self.depth_compare
    }

    /// Whether depth writes are enabled.
    pub fn depth_write_enabled(&self) -> bool {
        self.depth_write_enabled
    }

    /// Build the Metal descriptor.
    fn to_mtl(self) -> Retained<MTLDepthStencilDescriptor> {
        let descriptor = MTLDepthStencilDescriptor::new();
        descriptor.setDepthCompareFunction(self.depth_compare.to_mtl());
        descriptor.setDepthWriteEnabled(self.depth_write_enabled);
        if let Some(front) = &self.front {
            descriptor.setFrontFaceStencil(Some(&front.to_mtl()));
        }
        if let Some(back) = &self.back {
            descriptor.setBackFaceStencil(Some(&back.to_mtl()));
        }
        descriptor
    }
}

impl StencilDescriptor {
    /// Build the Metal descriptor.
    fn to_mtl(self) -> Retained<MTLStencilDescriptor> {
        let descriptor = MTLStencilDescriptor::new();
        descriptor.setStencilCompareFunction(self.compare.to_mtl());
        descriptor.setStencilFailureOperation(self.stencil_fail.to_mtl());
        descriptor.setDepthFailureOperation(self.depth_fail.to_mtl());
        descriptor.setDepthStencilPassOperation(self.depth_stencil_pass.to_mtl());
        descriptor.setReadMask(self.read_mask);
        descriptor.setWriteMask(self.write_mask);
        descriptor
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device() -> Option<Device> {
        Device::system_default().ok()
    }

    #[test]
    fn default_state_builds() {
        let Some(device) = device() else {
            return;
        };
        let descriptor = DepthStencilDescriptor::new();
        assert_eq!(descriptor.depth_compare(), CompareFunction::Always);
        assert!(!descriptor.depth_write_enabled());
        DepthStencilState::new(&device, &descriptor).expect("default depth/stencil state");
    }

    #[test]
    fn depth_test_with_write_builds() {
        let Some(device) = device() else {
            return;
        };
        let descriptor = DepthStencilDescriptor::new()
            .with_depth_compare(CompareFunction::LessEqual)
            .with_depth_write(true);
        assert_eq!(descriptor.depth_compare(), CompareFunction::LessEqual);
        assert!(descriptor.depth_write_enabled());
        DepthStencilState::new(&device, &descriptor).expect("depth-tested state");
    }

    #[test]
    fn stencil_state_builds_for_several_configurations() {
        let Some(device) = device() else {
            return;
        };

        let masked = StencilDescriptor {
            compare: CompareFunction::Equal,
            stencil_fail: StencilOp::Replace,
            depth_fail: StencilOp::IncrementWrap,
            depth_stencil_pass: StencilOp::Keep,
            read_mask: 0x0f,
            write_mask: 0x01,
        };
        DepthStencilState::new(
            &device,
            &DepthStencilDescriptor::new()
                .with_depth_compare(CompareFunction::Less)
                .with_depth_write(true)
                .with_front_stencil(masked)
                .with_back_stencil(StencilDescriptor::new()),
        )
        .expect("two-sided stencil state");

        DepthStencilState::new(
            &device,
            &DepthStencilDescriptor::new().with_front_stencil(StencilDescriptor {
                compare: CompareFunction::Never,
                stencil_fail: StencilOp::Invert,
                depth_fail: StencilOp::Zero,
                depth_stencil_pass: StencilOp::DecrementClamp,
                ..StencilDescriptor::new()
            }),
        )
        .expect("front-only stencil state");
    }

    #[test]
    fn depth_stencil_state_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<DepthStencilState>();
        assert_send_sync::<DepthStencilDescriptor>();
    }
}
