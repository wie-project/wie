//! The GPU device and the capability queries draw validation depends on.

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::{MTLDevice, MTLGPUFamily};

use crate::command::CommandQueue;
use crate::error::{Error, Result};

/// The Metal GPU families this crate distinguishes.
///
/// Apple silicon reports one of the `Apple…` variants (M1 is `Apple7`, M2
/// `Apple8`, M3 and later `Apple9`); Macs whose GPU is not an Apple-designed
/// part report [`GpuFamily::Mac2`] or none at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GpuFamily {
    /// Apple GPU family 7: A14 and M1.
    Apple7,
    /// Apple GPU family 8: A16 and M2.
    Apple8,
    /// Apple GPU family 9: A17 and M3.
    Apple9,
    /// Mac GPU family 2.
    Mac2,
    /// Metal 3 feature set.
    Metal3,
    /// Metal 4 feature set.
    Metal4,
}

impl GpuFamily {
    fn to_mtl(self) -> MTLGPUFamily {
        match self {
            Self::Apple7 => MTLGPUFamily::Apple7,
            Self::Apple8 => MTLGPUFamily::Apple8,
            Self::Apple9 => MTLGPUFamily::Apple9,
            Self::Mac2 => MTLGPUFamily::Mac2,
            Self::Metal3 => MTLGPUFamily::Metal3,
            Self::Metal4 => MTLGPUFamily::Metal4,
        }
    }
}

/// Widest 2D texture every Apple GPU family accepts, per side.
const APPLE_MAX_TEXTURE_2D: u32 = 16384;
/// Width of the Metal 1 baseline, for a device that reports no Apple family.
const LEGACY_MAX_TEXTURE_2D: u32 = 8192;
/// Buffer offset alignment on Apple GPUs, in bytes.
const APPLE_BUFFER_OFFSET_ALIGNMENT: u64 = 4;
/// Conservative buffer offset alignment for non-Apple Mac GPUs, in bytes.
const LEGACY_BUFFER_OFFSET_ALIGNMENT: u64 = 256;

/// A Metal GPU device. Cheap to clone (reference counted).
///
/// Safe to share between threads: Metal documents `MTLDevice` as thread-safe.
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

    /// The device's name, e.g. `Apple M3`.
    pub fn name(&self) -> String {
        self.raw.name().to_string()
    }

    /// Whether CPU and GPU share one physical memory pool.
    ///
    /// True on every Apple silicon Mac, which is what makes CPU-visible
    /// buffers usable without staging copies.
    pub fn has_unified_memory(&self) -> bool {
        self.raw.hasUnifiedMemory()
    }

    /// The largest width or height, in pixels, of a 2D texture this device
    /// accepts.
    ///
    /// Metal exposes no query for this limit, so it follows the GPU family:
    /// every Apple family (Apple7 and up) takes 16384, and a Mac without one
    /// gets the Metal 1 baseline of 8192. Reporting the baseline on an older
    /// part costs a rejected allocation, never an out-of-bounds write.
    pub fn max_texture_size_2d(&self) -> u32 {
        if self.is_apple_gpu() {
            APPLE_MAX_TEXTURE_2D
        } else {
            LEGACY_MAX_TEXTURE_2D
        }
    }

    /// The largest buffer this device can allocate, in bytes.
    pub fn max_buffer_length(&self) -> u64 {
        u64::try_from(self.raw.maxBufferLength()).unwrap_or(u64::MAX)
    }

    /// The alignment, in bytes, that a vertex or constant buffer offset passed
    /// to `setVertexBufferOffset` / `setFragmentBufferOffset` must have.
    ///
    /// Apple GPUs take 4; a Mac GPU outside the Apple families gets 256, which
    /// is over-aligned for some of them but never under-aligned — over-aligning
    /// an offset is always legal, under-aligning is not.
    pub fn min_buffer_offset_alignment(&self) -> u64 {
        if self.is_apple_gpu() {
            APPLE_BUFFER_OFFSET_ALIGNMENT
        } else {
            LEGACY_BUFFER_OFFSET_ALIGNMENT
        }
    }

    /// Whether the device reports the given GPU family.
    pub fn supports_family(&self, family: GpuFamily) -> bool {
        self.raw.supportsFamily(family.to_mtl())
    }

    /// Whether the device can sample Block Compression (BC1-BC3) textures.
    ///
    /// Apple silicon answers true; a texture created from a BC format on a
    /// device that answers false is rejected instead of sampled as garbage.
    pub fn supports_bc_texture_compression(&self) -> bool {
        self.raw.supportsBCTextureCompression()
    }

    /// Whether a depth32-float/stencil8 texture is usable on this device.
    ///
    /// Metal has no direct query, so this follows the GPU family: every Apple
    /// family carries `Depth32Float_Stencil8`, and a device reporting none of
    /// them answers false, which makes the combined depth/stencil path
    /// unavailable rather than unvalidated.
    pub fn supports_depth32_stencil8(&self) -> bool {
        self.is_apple_gpu()
    }

    /// Whether this is an Apple-designed GPU (Apple7, Apple8, Apple9 or Mac2).
    pub fn is_apple_gpu(&self) -> bool {
        self.supports_family(GpuFamily::Apple7)
            || self.supports_family(GpuFamily::Apple8)
            || self.supports_family(GpuFamily::Apple9)
            || self.supports_family(GpuFamily::Mac2)
    }

    /// A new command queue submitting to this device.
    ///
    /// # Errors
    ///
    /// [`Error::Creation`] when Metal returns no queue.
    pub fn new_command_queue(&self) -> Result<CommandQueue> {
        self.raw
            .newCommandQueue()
            .map(|raw| CommandQueue { raw })
            .ok_or(Error::Creation("command queue"))
    }

    /// Whether the device supports hardware ray tracing (`supportsRaytracing`).
    #[must_use]
    pub fn supports_raytracing(&self) -> bool {
        self.raw.supportsRaytracing()
    }

    /// Whether ray tracing is supported inside render passes (`supportsRaytracingFromRender`).
    #[must_use]
    pub fn supports_raytracing_from_render(&self) -> bool {
        self.raw.supportsRaytracingFromRender()
    }

    /// Whether the device supports the Metal 4 GPU family (`MTLGPUFamily::Metal4`).
    #[must_use]
    pub fn supports_metal4(&self) -> bool {
        self.raw.supportsFamily(MTLGPUFamily::Metal4)
    }

    /// The underlying Metal object, for sibling modules.
    pub(crate) fn raw(&self) -> &ProtocolObject<dyn MTLDevice> {
        &self.raw
    }
}

impl std::fmt::Debug for Device {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Device")
            .field("name", &self.name())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device() -> Option<Device> {
        Device::system_default().ok()
    }

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn device_is_send_and_sync() {
        assert_send_sync::<Device>();
    }

    #[test]
    fn queries_agree_with_metal() {
        let Some(device) = device() else {
            return;
        };
        assert!(!device.name().is_empty(), "device has no name");
        assert_eq!(
            device.has_unified_memory(),
            device.raw().hasUnifiedMemory(),
            "unified memory query diverges from Metal"
        );
        assert_eq!(
            device.max_buffer_length(),
            u64::try_from(device.raw().maxBufferLength()).unwrap_or(u64::MAX),
            "max buffer length diverges from Metal"
        );
        assert_eq!(
            device.supports_bc_texture_compression(),
            device.raw().supportsBCTextureCompression(),
            "BC texture query diverges from Metal"
        );
        assert!(
            device.max_buffer_length() >= 256 << 20,
            "max buffer length {} is below 256 MiB",
            device.max_buffer_length()
        );
    }

    #[test]
    fn apple_silicon_limits() {
        let Some(device) = device() else {
            return;
        };
        let apple = device.supports_family(GpuFamily::Apple7)
            || device.supports_family(GpuFamily::Apple8)
            || device.supports_family(GpuFamily::Apple9);
        if !apple && !device.supports_family(GpuFamily::Mac2) {
            assert_eq!(device.max_texture_size_2d(), LEGACY_MAX_TEXTURE_2D);
            return;
        }
        assert_eq!(device.max_texture_size_2d(), 16384);
        assert_eq!(device.min_buffer_offset_alignment(), 4);
        assert!(device.supports_depth32_stencil8());
    }

    #[test]
    fn texture_limit_is_a_power_of_two() {
        let Some(device) = device() else {
            return;
        };
        let limit = device.max_texture_size_2d();
        assert!(
            limit >= 8192,
            "2D texture limit {limit} below the Metal 1 baseline"
        );
        assert!(
            limit.is_power_of_two(),
            "2D texture limit {limit} is not a power of two"
        );
        let alignment = device.min_buffer_offset_alignment();
        assert!(
            alignment.is_power_of_two(),
            "alignment {alignment} is not a power of two"
        );
    }

    #[test]
    fn command_queue_can_be_created() {
        let Some(device) = device() else {
            return;
        };
        assert!(device.new_command_queue().is_ok(), "no command queue");
    }
}
