//! `VkDeviceMemory`, buffers, images, image views, and samplers.
//!
//! # Memory is GPU memory when the host has a GPU
//!
//! `vkAllocateMemory` asks [`crate::gpu::shared_gpu`] for a `safe_metal` buffer
//! in `StorageMode::Shared` — the same physical bytes the Metal device maps — so
//! a compute dispatch reads what the guest wrote and the guest reads back what
//! the GPU wrote. `safe-metal` is macOS-only, so a host without it, or without a
//! Metal device, or asking for more than the device's largest buffer backs the
//! same allocation with `Vec<u8>`: every API keeps its semantics and only the
//! physical location of the bytes changes.
//!
//! # Mapped memory is a guest-heap block
//!
//! Vulkan's `vkMapMemory` hands the application a *host* pointer it writes
//! through. There is no such pointer here, so the mapping allocates a
//! guest-addressable block of the requested size, copies the current contents
//! into it, and answers with that address. `vkUnmapMemory` and
//! `vkFlushMappedMemoryRanges` copy the block back into the allocation;
//! `vkInvalidateMappedMemoryRanges` copies the other way. A program that maps,
//! writes and unmaps therefore sees exactly what it wrote, which is the whole
//! contract `HOST_COHERENT` memory makes — this host reports coherent types, so
//! no flush is required for correctness and a program that flushes anyway is
//! answered correctly.
//!
//! # Images carry a host mirror
//!
//! A `VkImage` here is a `safe_metal::texture::Texture` when the host has a GPU,
//! plus a `Vec<u8>` mirror of mip 0 in every format. The mirror is what
//! `vkCmdCopyImageToBuffer` reads on a host without a GPU, and what a
//! `vkCmdCopyBufferToImage` writes before the GPU texture is refreshed — so the
//! two paths agree byte for byte instead of the CPU path silently answering
//! zeros.
#![expect(
    dead_code,
    reason = "Vulkan create-info records: see the Recorded state note above"
)]

use super::{
    HandlerContext, VK_ERROR_FORMAT_NOT_SUPPORTED, VK_ERROR_INITIALIZATION_FAILED,
    VK_ERROR_MEMORY_MAP_FAILED, VK_ERROR_OUT_OF_DEVICE_MEMORY, VK_ERROR_OUT_OF_HOST_MEMORY,
    VK_SUCCESS, WinApiHandlerResult, arg, bytes_at, finish_result, finish_success, offset_of,
    u32_at, u64_at,
};
use anyhow::{Context, Result};
use wie_cpu::CpuEngine;

/// The alignment `vkGetBufferMemoryRequirements` reports, and the one
/// `VkPhysicalDeviceLimits::minStorageBufferOffsetAlignment` advertises.
///
/// 16 rather than Metal's 4: a shader that indexes an aligned offset is faster
/// and a guest that honours 16 always honours 4.
pub(crate) const MIN_STORAGE_BUFFER_OFFSET_ALIGNMENT: u64 = 16;

/// `VkPhysicalDeviceLimits::maxPushConstantsSize`.
///
/// Metal's inline-argument limit is 4096 bytes; 128 is the floor every Vulkan
/// implementation must support, and a push-constant block is read through
/// `setBytes`, whose buffer slot [`super::shader::PUSH_CONSTANT_SLOT`] reserves.
pub(crate) const MAX_PUSH_CONSTANT_SIZE: u32 = 128;

/// `VK_WHOLE_SIZE`.
const WHOLE_SIZE: u64 = u64::MAX;

/// The largest 2D texture this host can create.
pub(crate) fn max_texture_size_2d() -> u32 {
    #[cfg(target_os = "macos")]
    {
        if let Some(gpu) = crate::gpu::shared_gpu() {
            return gpu.max_texture_size_2d();
        }
    }
    8192
}

pub(crate) const VK_FORMAT_B8G8R8A8_UNORM: u32 = 44;
#[cfg(test)]
pub(crate) const VK_FORMAT_R8G8B8A8_SRGB: u32 = 43;

/// Whether `format` has a `safe_metal::texture::PixelFormat` behind it.
pub(crate) fn is_supported_format(format: u32) -> bool {
    pixel_format(format).is_some()
}

/// Declare the formats: name, bytes per texel (or per 4x4 block), and the
/// `VkFormat` numbers (`vulkan_core.h`) that use it.
macro_rules! formats {
    ($($(#[$doc:meta])* $tag:ident $bytes:literal $vk:pat,)*) => {
        /// A pixel format named without a `safe-metal` type.
        ///
        /// The tag exists so [`pixel_format`] answers the same value on a host
        /// without Metal — `vkGetPhysicalDeviceFormatProperties` is an
        /// instance-level query that must not depend on a device — and converts
        /// inside `safe-metal`'s own vocabulary only where one exists.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub(crate) enum PixelFormatTag {
            $($(#[$doc])* $tag,)*
        }

        /// The Metal pixel format for one `VkFormat`.
        ///
        /// `None` for a format this host cannot back, which every caller turns
        /// into `VK_ERROR_FORMAT_NOT_SUPPORTED` — a loud answer where a
        /// substitute would be a silently wrong colour.
        pub(crate) fn pixel_format(format: u32) -> Option<PixelFormatTag> {
            Some(match format {
                $($vk => PixelFormatTag::$tag,)*
                _ => return None,
            })
        }

        impl PixelFormatTag {
            /// Bytes one texel (or one BC block) occupies.
            pub(crate) const fn bytes_per_texel(self) -> u64 {
                match self {
                    $(Self::$tag => $bytes,)*
                }
            }

            /// The `safe_metal` pixel format behind this tag.
            #[cfg(target_os = "macos")]
            pub(crate) const fn to_safe_metal(self) -> safe_metal::texture::PixelFormat {
                match self {
                    $(Self::$tag => safe_metal::texture::PixelFormat::$tag,)*
                }
            }
        }
    };
}

formats! {
    /// `VK_FORMAT_R5G6B5_UNORM_PACK16`; Metal names it from the low bits up.
    B5G6R5Unorm 2 4,
    /// `VK_FORMAT_A1R5G5B5_UNORM_PACK16`, likewise.
    Bgr5a1Unorm 2 8,
    R8Unorm 1 9,
    R8Snorm 1 10,
    R8Uint 1 13,
    R8Sint 1 14,
    Rg8Unorm 2 16,
    Rg8Snorm 2 17,
    Rg8Uint 2 20,
    Rg8Sint 2 21,
    /// Also the sRGB format and the same bytes under their `PACK32` names: a
    /// gamma-space texture read as linear is a documented limitation.
    Rgba8Unorm 4 37 | 43 | 51 | 57,
    Rgba8Snorm 4 38 | 52,
    Rgba8Uint 4 41 | 55,
    Rgba8Sint 4 42 | 56,
    /// Also the sRGB format, as above.
    Bgra8Unorm 4 44 | 50,
    Rgb10a2Unorm 4 64,
    Rgb10a2Uint 4 68,
    R16Unorm 2 70,
    R16Snorm 2 71,
    R16Uint 2 74,
    R16Sint 2 75,
    R16Float 2 76,
    Rg16Unorm 4 77,
    Rg16Snorm 4 78,
    Rg16Uint 4 81,
    Rg16Sint 4 82,
    Rg16Float 4 83,
    Rgba16Unorm 8 91,
    Rgba16Snorm 8 92,
    Rgba16Uint 8 95,
    Rgba16Sint 8 96,
    Rgba16Float 8 97,
    R32Uint 4 98,
    R32Sint 4 99,
    R32Float 4 100,
    Rg32Uint 8 101,
    Rg32Sint 8 102,
    Rg32Float 8 103,
    Rgba32Uint 16 107,
    Rgba32Sint 16 108,
    Rgba32Float 16 109,
    Rg11b10Float 4 122,
    Rgb9e5Float 4 123,
    Depth16Unorm 2 124,
    Depth32Float 4 126,
    Stencil8 1 127,
    Depth32FloatStencil8 8 130,
    Bc1Rgba 8 131 | 133,
    Bc1RgbaSrgb 8 132 | 134,
    Bc2Rgba 16 135,
    Bc2RgbaSrgb 16 136,
    Bc3Rgba 16 137,
    Bc3RgbaSrgb 16 138,
    Bc4RUnorm 8 139,
    Bc4RSnorm 8 140,
    Bc5RgUnorm 16 141,
    Bc5RgSnorm 16 142,
    Bc6HUfloat 16 143,
    Bc6HFloat 16 144,
    Bc7RgbaUnorm 16 145,
    Bc7RgbaUnormSrgb 16 146,
}

impl PixelFormatTag {
    /// Texels per block: BC formats are 4x4.
    pub(crate) const fn block_extent(self) -> (u32, u32) {
        if self.is_compressed() { (4, 4) } else { (1, 1) }
    }

    /// Whether the format is block-compressed, and therefore cannot be a
    /// render target.
    pub(crate) const fn is_compressed(self) -> bool {
        matches!(
            self,
            Self::Bc1Rgba
                | Self::Bc1RgbaSrgb
                | Self::Bc2Rgba
                | Self::Bc2RgbaSrgb
                | Self::Bc3Rgba
                | Self::Bc3RgbaSrgb
                | Self::Bc4RUnorm
                | Self::Bc4RSnorm
                | Self::Bc5RgUnorm
                | Self::Bc5RgSnorm
                | Self::Bc6HUfloat
                | Self::Bc6HFloat
                | Self::Bc7RgbaUnorm
                | Self::Bc7RgbaUnormSrgb
        )
    }

    /// Whether the format holds depth, stencil or both.
    pub(crate) const fn is_depth_stencil(self) -> bool {
        matches!(
            self,
            Self::Depth16Unorm | Self::Depth32Float | Self::Stencil8 | Self::Depth32FloatStencil8
        )
    }
}

// ── Records ────────────────────────────────────────────────────────────────

/// Where a `VkDeviceMemory`'s bytes live.
#[derive(Debug)]
enum Backing {
    /// The GPU's shared memory: the same bytes the Metal device reads.
    #[cfg(target_os = "macos")]
    Gpu(safe_metal::buffer::Buffer),
    /// Host memory, for a host with no GPU.
    Host(Vec<u8>),
}

/// One `VkDeviceMemory` allocation.
#[derive(Debug)]
pub(crate) struct DeviceMemory {
    /// `allocationSize` the guest asked for.
    pub(crate) size: u64,
    /// The `memoryTypeIndex` it asked for.
    pub(crate) memory_type: u32,
    /// Where the bytes are.
    backing: Backing,
    /// The guest-heap block the range is mapped at, while it is mapped.
    mapped: Option<Mapped>,
}

/// One in-flight `vkMapMemory`.
#[derive(Debug)]
struct Mapped {
    /// The guest-addressable block the application writes through.
    address: u64,
    /// Where the mapped range starts inside the allocation.
    offset: u64,
    /// How long it is.
    size: u64,
}

impl Backing {
    /// `len` bytes starting at `start`, or `None` past the end.
    fn read(&self, start: u64, len: u64) -> Option<Vec<u8>> {
        let range = checked_range(start, len, self.len())?;
        match self {
            #[cfg(target_os = "macos")]
            Self::Gpu(buffer) => {
                let mut bytes = vec![0_u8; usize::try_from(range.1).ok()?];
                buffer.read_bytes(range.0, &mut bytes).ok()?;
                Some(bytes)
            }
            Self::Host(bytes) => {
                let start = usize::try_from(range.0).ok()?;
                let end = usize::try_from(range.0.checked_add(range.1)?).ok()?;
                Some(bytes.get(start..end)?.to_vec())
            }
        }
    }

    /// Write `bytes` at `start`, reporting whether the range was inside.
    fn write(&mut self, start: u64, bytes: &[u8]) -> bool {
        let Some(range) = checked_range(
            start,
            u64::try_from(bytes.len()).unwrap_or(u64::MAX),
            self.len(),
        ) else {
            return false;
        };
        match self {
            #[cfg(target_os = "macos")]
            Self::Gpu(buffer) => buffer.write_bytes(range.0, bytes).is_ok(),
            Self::Host(host) => {
                let Ok(start) = usize::try_from(range.0) else {
                    return false;
                };
                let Ok(end) = usize::try_from(range.0.saturating_add(range.1)) else {
                    return false;
                };
                let Some(slot) = host.get_mut(start..end) else {
                    return false;
                };
                slot.copy_from_slice(bytes);
                true
            }
        }
    }

    /// How many bytes the backing holds.
    fn len(&self) -> u64 {
        match self {
            #[cfg(target_os = "macos")]
            Self::Gpu(buffer) => buffer.len(),
            Self::Host(bytes) => u64::try_from(bytes.len()).unwrap_or(0),
        }
    }
}

/// `(start, len)` when the range fits inside `limit`.
fn checked_range(start: u64, len: u64, limit: u64) -> Option<(u64, u64)> {
    let end = start.checked_add(len)?;
    if end > limit {
        return None;
    }
    Some((start, len))
}

impl DeviceMemory {
    /// Allocate one `VkDeviceMemory`.
    ///
    /// `gpu` is the process's device when the host has one. A Metal buffer that
    /// cannot be created (a request past `maxBufferLength`, say) falls back to
    /// host memory with a warning rather than failing the allocation: a Vulkan
    /// program that only needs the bytes still gets them.
    pub(crate) fn allocate(
        size: u64,
        memory_type: u32,
        #[cfg(target_os = "macos")] gpu: Option<&crate::gpu::GpuDevice>,
    ) -> Result<Self, String> {
        if size == 0 {
            return Err("VkMemoryAllocateInfo::allocationSize must be non-zero".to_owned());
        }
        #[cfg(target_os = "macos")]
        if let Some(gpu) = gpu {
            match safe_metal::buffer::Buffer::new(
                gpu.device(),
                size,
                safe_metal::buffer::StorageMode::Shared,
            ) {
                Ok(buffer) => {
                    return Ok(Self {
                        size,
                        memory_type,
                        backing: Backing::Gpu(buffer),
                        mapped: None,
                    });
                }
                Err(error) => tracing::warn!(
                    target: "wiegui",
                    %error,
                    size,
                    "vkAllocateMemory fell back to host memory"
                ),
            }
        }
        // A host allocation past `usize` cannot be backed on this host at all.
        let length = usize::try_from(size)
            .map_err(|_| "allocation is larger than this host can address".to_owned())?;
        Ok(Self {
            size,
            memory_type,
            backing: Backing::Host(vec![0_u8; length]),
            mapped: None,
        })
    }

    /// The Metal buffer behind this allocation, when it is a GPU allocation.
    #[cfg(target_os = "macos")]
    pub(crate) fn gpu_buffer(&self) -> Option<&safe_metal::buffer::Buffer> {
        match &self.backing {
            Backing::Gpu(buffer) => Some(buffer),
            Backing::Host(_) => None,
        }
    }

    /// `len` bytes at `start`, read through the GPU when the memory lives there.
    pub(crate) fn read_range(&self, start: u64, len: u64) -> Option<Vec<u8>> {
        self.backing.read(start, len)
    }

    /// Write `bytes` at `start`.
    pub(crate) fn write_range(&mut self, start: u64, bytes: &[u8]) -> bool {
        self.backing.write(start, bytes)
    }

    /// The guest address the range is mapped at, while it is mapped.
    pub(crate) fn mapped_address(&self) -> Option<u64> {
        self.mapped.as_ref().map(|mapped| mapped.address)
    }
}

/// One `VkBuffer`.
#[derive(Debug)]
pub(crate) struct BufferObject {
    /// `VkBufferCreateInfo::size`.
    pub(crate) size: u64,
    /// `VkBufferCreateInfo::usage`.
    pub(crate) usage: u32,
    /// The `VkDeviceMemory` it was bound to, or `0` before its binding.
    pub(crate) memory: u64,
    /// The byte offset inside that allocation.
    pub(crate) offset: u64,
}

/// One `VkImage`.
#[derive(Debug)]
pub(crate) struct ImageObject {
    /// Mip 0 width.
    pub(crate) width: u32,
    /// Mip 0 height.
    pub(crate) height: u32,
    /// `VkImageCreateInfo::format`.
    pub(crate) format: u32,
    /// `VkImageCreateInfo::mipLevels`.
    pub(crate) mip_levels: u32,
    /// `VkImageCreateInfo::arrayLayers`.
    pub(crate) array_layers: u32,
    /// `VkImageCreateInfo::usage`.
    pub(crate) usage: u32,
    /// The `VkDeviceMemory` it was bound to, or `0`.
    pub(crate) memory: u64,
    /// The byte offset inside that allocation.
    pub(crate) offset: u64,
    /// Mip 0's texels, row-major and tightly packed: what a copy reads on a host
    /// without a GPU.
    pub(crate) mirror: Vec<u8>,
    /// The GPU texture, when the host has a device.
    #[cfg(target_os = "macos")]
    pub(crate) texture: Option<safe_metal::texture::Texture>,
}

impl ImageObject {
    /// Bytes one row of mip 0 occupies, texels packed tightly.
    pub(crate) fn row_pitch(&self) -> u64 {
        let Some(tag) = pixel_format(self.format) else {
            return 0;
        };
        let (block_width, _) = tag.block_extent();
        let width = u64::from(self.width).div_ceil(u64::from(block_width));
        width.saturating_mul(tag.bytes_per_texel())
    }

    /// Bytes mip 0 of one layer occupies.
    pub(crate) fn layer_size(&self) -> u64 {
        let Some(tag) = pixel_format(self.format) else {
            return 0;
        };
        let (_, block_height) = tag.block_extent();
        let rows = u64::from(self.height).div_ceil(u64::from(block_height));
        self.row_pitch().saturating_mul(rows)
    }
}

/// One `VkImageView`.
#[derive(Debug)]
pub(crate) struct ImageView {
    /// The image it views.
    pub(crate) image: u64,
    /// The format it declares.
    pub(crate) format: u32,
    /// `VkImageViewType`.
    pub(crate) view_type: u32,
}

/// One `VkSampler`.
///
/// Recorded so `vkCreateSampler` / `vkDestroySampler` keep their lifetimes, and
/// so a descriptor write can tell a real sampler from a stale handle. Metal's
/// sampler state is created by `safe-metal` at the point a compute encoder binds
/// one, which is why no Metal object is stored here.
#[derive(Debug)]
pub(crate) struct Sampler {
    /// `VkSamplerCreateInfo::magFilter`.
    pub(crate) mag_filter: u32,
    /// `VkSamplerCreateInfo::minFilter`.
    pub(crate) min_filter: u32,
    /// `VkSamplerCreateInfo::addressModeU`.
    pub(crate) address_mode_u: u32,
    /// `VkSamplerCreateInfo::maxAnisotropy`.
    pub(crate) max_anisotropy: u32,
}

// ── Cross-module helpers ───────────────────────────────────────────────────

/// The bytes `start..start + len` of a bound `VkBuffer`, read through the GPU
/// when the memory behind it lives there.
pub(crate) fn read_buffer(
    state: &super::VulkanState,
    buffer: u64,
    start: u64,
    len: u64,
) -> Option<Vec<u8>> {
    let record = state.buffers.get(&buffer)?;
    let memory = state.memories.get(&record.memory)?;
    let offset = record.offset.checked_add(start)?;
    let end = offset.checked_add(len)?;
    if end > record.offset.checked_add(record.size)? {
        return None;
    }
    memory.read_range(offset, len)
}

/// Write `bytes` into a bound `VkBuffer` at `start`.
pub(crate) fn write_buffer(
    state: &mut super::VulkanState,
    buffer: u64,
    start: u64,
    bytes: &[u8],
) -> bool {
    let Some(record) = state.buffers.get(&buffer) else {
        return false;
    };
    let Some(offset) = record.offset.checked_add(start) else {
        return false;
    };
    let Some(end) = offset.checked_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX)) else {
        return false;
    };
    if end > record.offset.saturating_add(record.size) {
        return false;
    }
    let Some(memory) = state.memories.get_mut(&record.memory) else {
        return false;
    };
    memory.write_range(offset, bytes)
}

/// A bound buffer's Metal object and the byte offset it starts at.
#[cfg(target_os = "macos")]
pub(crate) fn gpu_window(
    state: &super::VulkanState,
    buffer: u64,
) -> Option<(&safe_metal::buffer::Buffer, u64)> {
    let record = state.buffers.get(&buffer)?;
    let memory = state.memories.get(&record.memory)?;
    Some((memory.gpu_buffer()?, record.offset))
}

/// Upload `rows` into `image`'s mip 0 at `(x, y)`.
///
/// `bytes_per_row` is the guest's source pitch, which may be wider than the
/// image's own rows: only the blocks of each row are taken, so a pitch a guest
/// rounded up to a driver's alignment round-trips intact.
pub(crate) fn upload_image(
    image: &mut ImageObject,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    bytes_per_row: u64,
    rows: &[u8],
) -> bool {
    let Some(tag) = pixel_format(image.format) else {
        return false;
    };
    let row_pitch = image.row_pitch();
    if row_pitch == 0 {
        return false;
    }
    let (block_width, block_height) = tag.block_extent();
    // The region in blocks, so a BC format's 4x4 granularity is honoured.
    let blocks_wide = u64::from(width).div_ceil(u64::from(block_width));
    let blocks_high = u64::from(height).div_ceil(u64::from(block_height));
    let row_bytes = blocks_wide.saturating_mul(tag.bytes_per_texel());
    if blocks_high == 0 || row_bytes == 0 || bytes_per_row < row_bytes {
        return false;
    }
    let block_row = u64::from(y).div_ceil(u64::from(block_height));
    let block_column = u64::from(x).div_ceil(u64::from(block_width));
    for row in 0..blocks_high {
        let source_start = row.saturating_mul(bytes_per_row);
        let Ok(source_start) = usize::try_from(source_start) else {
            return false;
        };
        let Ok(row_length) = usize::try_from(row_bytes) else {
            return false;
        };
        let Some(source_end) = source_start.checked_add(row_length) else {
            return false;
        };
        let Some(source) = rows.get(source_start..source_end) else {
            return false;
        };
        let destination_row = block_row.saturating_add(row);
        let destination_start = destination_row
            .saturating_mul(row_pitch)
            .saturating_add(block_column.saturating_mul(tag.bytes_per_texel()));
        let Ok(destination_start) = usize::try_from(destination_start) else {
            return false;
        };
        let Some(destination) = image
            .mirror
            .get_mut(destination_start..destination_start.saturating_add(source.len()))
        else {
            return false;
        };
        destination.copy_from_slice(source);
    }
    sync_texture(image);
    true
}

/// Refresh `image`'s GPU texture from its host mirror.
///
/// One whole-mip upload rather than one per region: `replace_region` takes a
/// texel rectangle, and a block-compressed region is not texel-shaped, so the
/// upload lives in one place and a BC image keeps its mirror as the source of
/// truth. A texture the host has no GPU for is a no-op.
pub(crate) fn sync_texture(image: &ImageObject) {
    #[cfg(target_os = "macos")]
    {
        let Some(texture) = image.texture.as_ref() else {
            return;
        };
        let Some(tag) = pixel_format(image.format) else {
            return;
        };
        let Ok(row_pitch) = u32::try_from(image.row_pitch()) else {
            return;
        };
        // A texture the host cannot upload into is not an error here: the host
        // mirror stays the source of truth and a sampling shader reads whatever
        // the last successful upload left.
        drop(texture.replace_region(0, 0, 0, image.width, image.height, &image.mirror, row_pitch));
        let _ = tag;
    }
}

/// Read `rows` of `image`'s mip 0 back out at `(x, y)`.
pub(crate) fn download_image(
    image: &ImageObject,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    bytes_per_row: u64,
    out: &mut [u8],
) -> bool {
    let Some(tag) = pixel_format(image.format) else {
        return false;
    };
    let row_pitch = image.row_pitch();
    if row_pitch == 0 {
        return false;
    }
    let (block_width, block_height) = tag.block_extent();
    let blocks_wide = u64::from(width).div_ceil(u64::from(block_width));
    let blocks_high = u64::from(height).div_ceil(u64::from(block_height));
    let row_bytes = blocks_wide.saturating_mul(tag.bytes_per_texel());
    if blocks_high == 0 || row_bytes == 0 || out.is_empty() {
        return false;
    }
    if u64::try_from(out.len()).unwrap_or(0) < bytes_per_row.saturating_mul(blocks_high) {
        return false;
    }
    let block_row = u64::from(y).div_ceil(u64::from(block_height));
    let block_column = u64::from(x).div_ceil(u64::from(block_width));
    for row in 0..blocks_high {
        let source_row = block_row.saturating_add(row);
        let source = source_row
            .saturating_mul(row_pitch)
            .saturating_add(block_column.saturating_mul(tag.bytes_per_texel()));
        let Ok(source) = usize::try_from(source) else {
            return false;
        };
        let Ok(source_end) = usize::try_from(
            source_row
                .saturating_mul(row_pitch)
                .saturating_add(row_pitch),
        ) else {
            return false;
        };
        let Some(from) = image.mirror.get(source..source_end) else {
            return false;
        };
        let Ok(destination) = usize::try_from(row.saturating_mul(bytes_per_row)) else {
            return false;
        };
        let Ok(row_length) = usize::try_from(row_bytes) else {
            return false;
        };
        let Some(to) = out.get_mut(destination..destination.saturating_add(row_length)) else {
            return false;
        };
        let Some(from) = from.get(..row_length) else {
            return false;
        };
        to.copy_from_slice(from);
    }
    true
}

// ── Handlers: memory ───────────────────────────────────────────────────────

/// Handles `vulkan-1.dll!vkAllocateMemory`.
pub(crate) fn handle_vk_allocate_memory(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let allocate_info = arg(ctx.engine, 1)?;
    let memory_out = arg(ctx.engine, 3)?;
    if allocate_info == 0 || memory_out == 0 {
        return finish_result(ctx, VK_ERROR_OUT_OF_HOST_MEMORY);
    }
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    // `VkMemoryAllocateInfo`: sType(0) pNext(8) allocationSize(16)
    // memoryTypeIndex(24). `sType` is `VK_STRUCTURE_TYPE_MEMORY_ALLOCATE_INFO`
    // (5).
    if u32_at(ctx.engine, allocate_info, 0)? != 5 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let size = u64_at(ctx.engine, allocate_info, 16)?;
    let memory_type = u32_at(ctx.engine, allocate_info, 24)?;
    if size == 0 || memory_type > 1 {
        return finish_result(ctx, VK_ERROR_OUT_OF_DEVICE_MEMORY);
    }
    #[cfg(target_os = "macos")]
    let gpu = ctx.state.vulkan().gpu_of(device);
    let allocation = DeviceMemory::allocate(
        size,
        memory_type,
        #[cfg(target_os = "macos")]
        gpu.as_ref().map(|gpu| gpu.as_ref()),
    );
    let allocation = match allocation {
        Ok(allocation) => allocation,
        Err(error) => {
            tracing::warn!(target: "wiegui", %error, "vkAllocateMemory failed");
            return finish_result(ctx, VK_ERROR_OUT_OF_DEVICE_MEMORY);
        }
    };
    let handle = ctx.state.vulkan().next_id();
    ctx.state.vulkan().memories.insert(handle, allocation);
    super::write_u64(ctx.engine, memory_out, handle)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkFreeMemory`.
pub(crate) fn handle_vk_free_memory(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let memory = arg(ctx.engine, 1)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    // A destroyed allocation may still have a live mapping; the guest block it
    // handed out belongs to the allocation and goes with it.
    if let Some(record) = ctx.state.vulkan().memories.remove(&memory)
        && let Some(mapped) = record.mapped.as_ref()
    {
        release_guest_block(ctx, mapped.address);
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkMapMemory`.
pub(crate) fn handle_vk_map_memory(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let memory = arg(ctx.engine, 1)?;
    let requested_offset = arg(ctx.engine, 2)?;
    let requested_size = arg(ctx.engine, 3)?;
    let data_out = arg(ctx.engine, 5)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let Some(record) = ctx.state.vulkan().memories.get(&memory) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    let (offset, size) = mapped_range(record.size, requested_offset, requested_size);
    if size == 0 {
        return finish_result(ctx, VK_ERROR_MEMORY_MAP_FAILED);
    }
    if record.mapped.is_some() {
        // Vulkan says a second map of the same range is the application's bug.
        return finish_result(ctx, VK_ERROR_MEMORY_MAP_FAILED);
    }
    let contents = record.read_range(offset, size).unwrap_or_default();
    let address = allocate_guest_block(ctx, size);
    if address == 0 {
        return finish_result(ctx, VK_ERROR_OUT_OF_HOST_MEMORY);
    }
    crate::guest_memory::write_bytes(ctx.engine, address, &contents)
        .context("failed to copy an allocation into its mapping")?;
    let Some(record) = ctx.state.vulkan().memories.get_mut(&memory) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    record.mapped = Some(Mapped {
        address,
        offset,
        size,
    });
    if data_out != 0 {
        super::write_u64(ctx.engine, data_out, address)?;
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkUnmapMemory`.
pub(crate) fn handle_vk_unmap_memory(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let memory = arg(ctx.engine, 1)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    unmap(ctx, memory)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkFlushMappedMemoryRanges`.
///
/// The reported memory types are already `HOST_COHERENT`, so nothing Vulkan
/// requires depends on this call. It still moves the bytes, because a program
/// that flushes and then dispatches must see its own writes regardless of what
/// the host promises.
pub(crate) fn handle_vk_flush_mapped_memory_ranges(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let count = u32::try_from(arg(ctx.engine, 1)?).unwrap_or(0);
    let ranges = arg(ctx.engine, 2)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let code = walk_mapped_ranges(ctx, count, ranges, true)?;
    finish_result(ctx, code)
}

/// Handles `vulkan-1.dll!vkInvalidateMappedMemoryRanges`.
pub(crate) fn handle_vk_invalidate_mapped_memory_ranges(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let count = u32::try_from(arg(ctx.engine, 1)?).unwrap_or(0);
    let ranges = arg(ctx.engine, 2)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let code = walk_mapped_ranges(ctx, count, ranges, false)?;
    finish_result(ctx, code)
}

/// Handles `vulkan-1.dll!vkGetDeviceMemoryCommitment`.
pub(crate) fn handle_vk_get_device_memory_commitment(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let memory = arg(ctx.engine, 1)?;
    let out = arg(ctx.engine, 2)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let Some(record) = ctx.state.vulkan().memories.get(&memory) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    let size = record.size;
    if out != 0 {
        super::write_u64(ctx.engine, out, size)?;
    }
    finish_success(ctx)
}

/// Walk one `VkMappedMemoryRange` array, copying each range in `to_backing`
/// direction (guest → allocation) or the other way.
fn walk_mapped_ranges(
    ctx: &mut HandlerContext<'_>,
    count: u32,
    ranges: u64,
    to_backing: bool,
) -> Result<i32> {
    if count == 0 {
        return Ok(VK_SUCCESS);
    }
    if ranges == 0 {
        return Ok(VK_ERROR_INITIALIZATION_FAILED);
    }
    for index in 0..count.min(1024) {
        // `VkMappedMemoryRange`: sType(0) pNext(8) memory(16) offset(24) size(32).
        let base = offset_of(ranges, u64::from(index).saturating_mul(40));
        let memory = u64_at(ctx.engine, base, 16)?;
        let requested_offset = u64_at(ctx.engine, base, 24)?;
        let requested_size = u64_at(ctx.engine, base, 32)?;
        if !to_backing {
            invalidate(ctx, memory, requested_offset, requested_size)?;
            continue;
        }
        let Some(record) = ctx.state.vulkan().memories.get(&memory) else {
            return Ok(VK_ERROR_INITIALIZATION_FAILED);
        };
        let Some(mapped) = record.mapped.as_ref() else {
            return Ok(VK_ERROR_MEMORY_MAP_FAILED);
        };
        let (offset, size) =
            clamp_mapped(mapped.offset, mapped.size, requested_offset, requested_size);
        if size == 0 {
            continue;
        }
        let bytes = bytes_at(
            ctx.engine,
            mapped.address,
            offset.saturating_sub(mapped.offset),
            usize::try_from(size).unwrap_or(0),
        )?;
        let start = mapped
            .offset
            .saturating_add(offset.saturating_sub(mapped.offset));
        if let Some(record) = ctx.state.vulkan().memories.get_mut(&memory) {
            record.write_range(start, &bytes);
        }
    }
    Ok(VK_SUCCESS)
}

/// Copy an allocation's bytes into its mapping.
fn invalidate(
    ctx: &mut HandlerContext<'_>,
    memory: u64,
    requested_offset: u64,
    requested_size: u64,
) -> Result<()> {
    let Some(record) = ctx.state.vulkan().memories.get(&memory) else {
        return Ok(());
    };
    let Some(mapped) = record.mapped.as_ref() else {
        return Ok(());
    };
    let (offset, size) = clamp_mapped(mapped.offset, mapped.size, requested_offset, requested_size);
    if size == 0 {
        return Ok(());
    }
    let (address, base) = (mapped.address, mapped.offset);
    let Some(bytes) = record.read_range(offset, size) else {
        return Ok(());
    };
    crate::guest_memory::write_bytes(
        ctx.engine,
        offset_of(address, offset.saturating_sub(base)),
        &bytes,
    )
}

/// Copy a mapping's bytes back into its allocation and release the block.
fn unmap(ctx: &mut HandlerContext<'_>, memory: u64) -> Result<()> {
    let Some(record) = ctx.state.vulkan().memories.get(&memory) else {
        return Ok(());
    };
    let Some(mapped) = record.mapped.as_ref() else {
        return Ok(());
    };
    let (address, offset, size) = (mapped.address, mapped.offset, mapped.size);
    let bytes = bytes_at(ctx.engine, address, 0, usize::try_from(size).unwrap_or(0))?;
    if let Some(record) = ctx.state.vulkan().memories.get_mut(&memory) {
        record.write_range(offset, &bytes);
        record.mapped = None;
    }
    release_guest_block(ctx, address);
    Ok(())
}

/// Copy every live mapping's bytes back into its allocation.
///
/// `vkQueueSubmit` uses this before recording: a program that writes through a
/// mapping and dispatches without flushing relies on Vulkan's coherence rules,
/// and the host honours that by syncing at submit.
pub(crate) fn flush_all_mapped(ctx: &mut HandlerContext<'_>) -> Result<()> {
    let ids = super::VulkanState::collect_ids(&ctx.state.vulkan().memories);
    for memory in ids {
        let Some(record) = ctx.state.vulkan().memories.get(&memory) else {
            continue;
        };
        let Some(mapped) = record.mapped.as_ref() else {
            continue;
        };
        let (address, offset, size) = (mapped.address, mapped.offset, mapped.size);
        let bytes = bytes_at(ctx.engine, address, 0, usize::try_from(size).unwrap_or(0))?;
        if let Some(record) = ctx.state.vulkan().memories.get_mut(&memory) {
            record.write_range(offset, &bytes);
        }
    }
    Ok(())
}

/// Refresh every live mapping from its allocation.
///
/// `vkQueueSubmit` uses this after the GPU finishes, so a dispatch's result
/// reaches the guest through the mapping it already holds.
pub(crate) fn invalidate_all_mapped(ctx: &mut HandlerContext<'_>) -> Result<()> {
    let ids = super::VulkanState::collect_ids(&ctx.state.vulkan().memories);
    for memory in ids {
        let Some(record) = ctx.state.vulkan().memories.get(&memory) else {
            continue;
        };
        let Some(mapped) = record.mapped.as_ref() else {
            continue;
        };
        let (address, base, size) = (mapped.address, mapped.offset, mapped.size);
        let Some(bytes) = record.read_range(base, size) else {
            continue;
        };
        crate::guest_memory::write_bytes(ctx.engine, address, &bytes)?;
    }
    Ok(())
}

/// `(offset, size)` for a `vkMapMemory` request.
fn mapped_range(total: u64, requested_offset: u64, requested_size: u64) -> (u64, u64) {
    let offset = requested_offset.min(total);
    let available = total.saturating_sub(offset);
    let size = if requested_size == WHOLE_SIZE {
        available
    } else {
        requested_size.min(available)
    };
    (offset, size)
}

/// `(offset, size)` of a flush/invalidate range, relative to the allocation.
fn clamp_mapped(
    mapped_offset: u64,
    mapped_size: u64,
    requested_offset: u64,
    requested_size: u64,
) -> (u64, u64) {
    let start = requested_offset.max(mapped_offset);
    let end = if requested_size == WHOLE_SIZE {
        mapped_offset.saturating_add(mapped_size)
    } else {
        requested_offset
            .saturating_add(requested_size)
            .min(mapped_offset.saturating_add(mapped_size))
    };
    if end <= start {
        return (start, 0);
    }
    (start, end.saturating_sub(start))
}

/// Allocate a guest block the application can address.
fn allocate_guest_block(ctx: &mut HandlerContext<'_>, size: u64) -> u64 {
    crate::kernel32::allocate_fake_heap_block(ctx.engine, &ctx.heap, size)
}

/// Return a guest block allocated by [`allocate_guest_block`].
fn release_guest_block(ctx: &mut HandlerContext<'_>, address: u64) {
    if address == 0 {
        return;
    }
    let mut heap = ctx
        .heap
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    heap.free_coherent(ctx.engine, address);
}

/// Write one `VkMemoryRequirements` (24 bytes).
fn write_requirements(
    engine: &mut dyn CpuEngine,
    address: u64,
    size: u64,
    alignment: u64,
) -> Result<()> {
    super::write_u64(engine, address, size)?;
    super::write_u64(engine, offset_of(address, 8), alignment)?;
    // Both reported memory types are `HOST_VISIBLE`, so either is a legal
    // backing for any resource.
    super::write_u32(engine, offset_of(address, 16), 0x3)
}

// ── Handlers: buffers ──────────────────────────────────────────────────────

/// Handles `vulkan-1.dll!vkCreateBuffer`.
pub(crate) fn handle_vk_create_buffer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let create_info = arg(ctx.engine, 1)?;
    let buffer_out = arg(ctx.engine, 3)?;
    if create_info == 0 || buffer_out == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    // `VkBufferCreateInfo`: sType(0) pNext(8) flags(16) size(24) usage(32).
    // `sType` is `VK_STRUCTURE_TYPE_BUFFER_CREATE_INFO` (12).
    if u32_at(ctx.engine, create_info, 0)? != 12 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let size = u64_at(ctx.engine, create_info, 24)?;
    let usage = u32_at(ctx.engine, create_info, 32)?;
    if size == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let handle = ctx.state.vulkan().next_id();
    ctx.state.vulkan().buffers.insert(
        handle,
        BufferObject {
            size,
            usage,
            memory: 0,
            offset: 0,
        },
    );
    super::write_u64(ctx.engine, buffer_out, handle)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkDestroyBuffer`.
pub(crate) fn handle_vk_destroy_buffer(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let buffer = arg(ctx.engine, 1)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    ctx.state.vulkan().buffers.remove(&buffer);
    finish_success(ctx)
}

/// Bind one buffer, reporting the `VkResult` the caller must return.
pub(crate) fn bind_buffer(
    state: &mut super::VulkanState,
    buffer: u64,
    memory: u64,
    offset: u64,
) -> i32 {
    let Some(record) = state.buffers.get(&buffer) else {
        return VK_ERROR_INITIALIZATION_FAILED;
    };
    let size = record.size;
    let Some(allocation) = state.memories.get(&memory) else {
        return VK_ERROR_INITIALIZATION_FAILED;
    };
    if record.memory != 0 {
        // Vulkan forbids rebinding a buffer that already has memory.
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let Some(end) = offset.checked_add(size) else {
        return VK_ERROR_OUT_OF_DEVICE_MEMORY;
    };
    if end > allocation.size || !offset.is_multiple_of(MIN_STORAGE_BUFFER_OFFSET_ALIGNMENT) {
        return VK_ERROR_OUT_OF_DEVICE_MEMORY;
    }
    if let Some(record) = state.buffers.get_mut(&buffer) {
        record.memory = memory;
        record.offset = offset;
    }
    VK_SUCCESS
}

/// Handles `vulkan-1.dll!vkBindBufferMemory`.
pub(crate) fn handle_vk_bind_buffer_memory(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let buffer = arg(ctx.engine, 1)?;
    let memory = arg(ctx.engine, 2)?;
    let offset = arg(ctx.engine, 3)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let code = bind_buffer(ctx.state.vulkan(), buffer, memory, offset);
    finish_result(ctx, code)
}

/// Handles `vulkan-1.dll!vkBindBufferMemory2`.
pub(crate) fn handle_vk_bind_buffer_memory2(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let count = u32::try_from(arg(ctx.engine, 1)?).unwrap_or(0);
    let infos = arg(ctx.engine, 2)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if count != 0 && infos == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let mut result = VK_SUCCESS;
    for index in 0..count {
        // `VkBindBufferMemoryInfo`: sType(0) pNext(8) buffer(16) memory(24)
        // memoryOffset(32).
        let base = offset_of(infos, u64::from(index).saturating_mul(40));
        let buffer = u64_at(ctx.engine, base, 16)?;
        let memory = u64_at(ctx.engine, base, 24)?;
        let offset = u64_at(ctx.engine, base, 32)?;
        let code = bind_buffer(ctx.state.vulkan(), buffer, memory, offset);
        if code != VK_SUCCESS && result == VK_SUCCESS {
            result = code;
        }
    }
    finish_result(ctx, result)
}

/// Handles `vulkan-1.dll!vkGetBufferMemoryRequirements`.
pub(crate) fn handle_vk_get_buffer_memory_requirements(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let buffer = arg(ctx.engine, 1)?;
    let out = arg(ctx.engine, 2)?;
    let Some(record) = ctx.state.vulkan().buffers.get(&buffer) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    let size = record.size;
    if !ctx.state.vulkan().devices.contains_key(&device) || out == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    write_requirements(ctx.engine, out, size, MIN_STORAGE_BUFFER_OFFSET_ALIGNMENT)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkGetBufferMemoryRequirements2`.
pub(crate) fn handle_vk_get_buffer_memory_requirements2(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let info = arg(ctx.engine, 1)?;
    let out = arg(ctx.engine, 2)?;
    if !ctx.state.vulkan().devices.contains_key(&device) || info == 0 || out == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    // `VkBufferMemoryRequirementsInfo2`: sType(0) pNext(8) buffer(16).
    let buffer = u64_at(ctx.engine, info, 16)?;
    let Some(record) = ctx.state.vulkan().buffers.get(&buffer) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    let size = record.size;
    // `VkMemoryRequirements2`: sType(0) pNext(8) memoryRequirements(16).
    write_requirements(
        ctx.engine,
        offset_of(out, 16),
        size,
        MIN_STORAGE_BUFFER_OFFSET_ALIGNMENT,
    )?;
    finish_success(ctx)
}

// ── Handlers: images ───────────────────────────────────────────────────────

/// Handles `vulkan-1.dll!vkCreateImage`.
pub(crate) fn handle_vk_create_image(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let create_info = arg(ctx.engine, 1)?;
    let image_out = arg(ctx.engine, 3)?;
    if create_info == 0 || image_out == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    // `VkImageCreateInfo`: sType(0) pNext(8) flags(16) imageType(20) format(24)
    // extent(28: width, height, depth) mipLevels(40) arrayLayers(44) samples(48)
    // tiling(52) usage(56). `sType` is `VK_STRUCTURE_TYPE_IMAGE_CREATE_INFO`
    // (14).
    if u32_at(ctx.engine, create_info, 0)? != 14 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let format = u32_at(ctx.engine, create_info, 24)?;
    let width = u32_at(ctx.engine, create_info, 28)?;
    let height = u32_at(ctx.engine, create_info, 32)?;
    let mip_levels = u32_at(ctx.engine, create_info, 40)?.max(1);
    let array_layers = u32_at(ctx.engine, create_info, 44)?.max(1);
    let usage = u32_at(ctx.engine, create_info, 56)?;
    let Some(tag) = pixel_format(format) else {
        return finish_result(ctx, VK_ERROR_FORMAT_NOT_SUPPORTED);
    };
    let limit = max_texture_size_2d();
    if width == 0 || height == 0 || width > limit || height > limit {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let row_pitch = {
        let (block_width, _) = tag.block_extent();
        u64::from(width)
            .div_ceil(u64::from(block_width))
            .saturating_mul(tag.bytes_per_texel())
    };
    let Some(mirror_len) = (|| {
        let (_, block_height) = tag.block_extent();
        let rows = u64::from(height).div_ceil(u64::from(block_height));
        usize::try_from(
            row_pitch
                .checked_mul(rows)?
                .checked_mul(u64::from(array_layers))?,
        )
        .ok()
    })() else {
        return finish_result(ctx, VK_ERROR_OUT_OF_HOST_MEMORY);
    };

    #[cfg(target_os = "macos")]
    let texture =
        ctx.state.vulkan().gpu_of(device).and_then(|gpu| {
            create_texture(gpu.device(), width, height, mip_levels, array_layers, tag)
        });

    let handle = ctx.state.vulkan().next_id();
    ctx.state.vulkan().images.insert(
        handle,
        ImageObject {
            width,
            height,
            format,
            mip_levels,
            array_layers,
            usage,
            memory: 0,
            offset: 0,
            mirror: vec![0_u8; mirror_len],
            #[cfg(target_os = "macos")]
            texture,
        },
    );
    super::write_u64(ctx.engine, image_out, handle)?;
    finish_success(ctx)
}

/// Create the GPU texture behind one `VkImage`.
#[cfg(target_os = "macos")]
fn create_texture(
    device: &safe_metal::device::Device,
    width: u32,
    height: u32,
    mip_levels: u32,
    array_layers: u32,
    tag: PixelFormatTag,
) -> Option<safe_metal::texture::Texture> {
    use safe_metal::texture::{StorageMode as TextureStorage, TextureDescriptor, TextureUsage};
    if array_layers != 1 {
        // `safe_metal`'s descriptor is 2D-only: a layered image keeps its host
        // mirror and no GPU texture, which a sampling shader sees as unbound.
        return None;
    }
    // A `VkImage` may be a render pass's attachment, so it is created with
    // `RENDER_TARGET` usage as well: a depth image needs it to be legal at all
    // (`safe-metal` refuses a depth format without it), and a colour image needs
    // it for `vkCmdBeginRenderPass` to draw into it. A block-compressed texture
    // cannot be a render target, so it keeps the two shader usages only.
    let usage = if tag.is_compressed() {
        TextureUsage::SHADER_READ
    } else {
        TextureUsage::SHADER_READ | TextureUsage::SHADER_WRITE | TextureUsage::RENDER_TARGET
    };
    let descriptor = TextureDescriptor::new(width, height, tag.to_safe_metal())
        .with_mip_levels(mip_levels)
        .with_storage_mode(TextureStorage::Shared)
        .with_usage(usage);
    match safe_metal::texture::Texture::new(device, &descriptor) {
        Ok(texture) => Some(texture),
        Err(error) => {
            tracing::warn!(
                target: "wiegui",
                %error,
                width,
                height,
                "vkCreateImage created no GPU texture"
            );
            None
        }
    }
}

/// Handles `vulkan-1.dll!vkDestroyImage`.
pub(crate) fn handle_vk_destroy_image(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let image = arg(ctx.engine, 1)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    ctx.state.vulkan().images.remove(&image);
    // A view of a destroyed image is stale; Vulkan makes that the application's
    // bug, so they are dropped rather than left to answer with freed contents.
    ctx.state
        .vulkan()
        .image_views
        .retain(|_, view| view.image != image);
    finish_success(ctx)
}

/// Bind one image, reporting the `VkResult` the caller must return.
fn bind_image(state: &mut super::VulkanState, image: u64, memory: u64, offset: u64) -> i32 {
    let Some(record) = state.images.get(&image) else {
        return VK_ERROR_INITIALIZATION_FAILED;
    };
    if record.memory != 0 {
        return VK_ERROR_INITIALIZATION_FAILED;
    }
    let required = record
        .layer_size()
        .saturating_mul(u64::from(record.array_layers));
    let Some(allocation) = state.memories.get(&memory) else {
        return VK_ERROR_INITIALIZATION_FAILED;
    };
    let Some(end) = offset.checked_add(required) else {
        return VK_ERROR_OUT_OF_DEVICE_MEMORY;
    };
    if end > allocation.size {
        return VK_ERROR_OUT_OF_DEVICE_MEMORY;
    }
    if let Some(record) = state.images.get_mut(&image) {
        record.memory = memory;
        record.offset = offset;
    }
    VK_SUCCESS
}

/// Handles `vulkan-1.dll!vkBindImageMemory`.
pub(crate) fn handle_vk_bind_image_memory(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let image = arg(ctx.engine, 1)?;
    let memory = arg(ctx.engine, 2)?;
    let offset = arg(ctx.engine, 3)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let code = bind_image(ctx.state.vulkan(), image, memory, offset);
    finish_result(ctx, code)
}

/// Handles `vulkan-1.dll!vkBindImageMemory2`.
pub(crate) fn handle_vk_bind_image_memory2(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let count = u32::try_from(arg(ctx.engine, 1)?).unwrap_or(0);
    let infos = arg(ctx.engine, 2)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if count != 0 && infos == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let mut result = VK_SUCCESS;
    for index in 0..count {
        // `VkBindImageMemoryInfo`: sType(0) pNext(8) image(16) memory(24)
        // memoryOffset(32).
        let base = offset_of(infos, u64::from(index).saturating_mul(40));
        let image = u64_at(ctx.engine, base, 16)?;
        let memory = u64_at(ctx.engine, base, 24)?;
        let offset = u64_at(ctx.engine, base, 32)?;
        let code = bind_image(ctx.state.vulkan(), image, memory, offset);
        if code != VK_SUCCESS && result == VK_SUCCESS {
            result = code;
        }
    }
    finish_result(ctx, result)
}

/// Handles `vulkan-1.dll!vkGetImageMemoryRequirements`.
pub(crate) fn handle_vk_get_image_memory_requirements(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let image = arg(ctx.engine, 1)?;
    let out = arg(ctx.engine, 2)?;
    let Some(record) = ctx.state.vulkan().images.get(&image) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    let size = record
        .layer_size()
        .saturating_mul(u64::from(record.array_layers));
    if !ctx.state.vulkan().devices.contains_key(&device) || out == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    write_requirements(ctx.engine, out, size, 1)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkGetImageMemoryRequirements2`.
pub(crate) fn handle_vk_get_image_memory_requirements2(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let info = arg(ctx.engine, 1)?;
    let out = arg(ctx.engine, 2)?;
    if !ctx.state.vulkan().devices.contains_key(&device) || info == 0 || out == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    // `VkImageMemoryRequirementsInfo2`: sType(0) pNext(8) image(16).
    let image = u64_at(ctx.engine, info, 16)?;
    let Some(record) = ctx.state.vulkan().images.get(&image) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    let size = record
        .layer_size()
        .saturating_mul(u64::from(record.array_layers));
    // `VkMemoryRequirements2`: sType(0) pNext(8) memoryRequirements(16).
    write_requirements(ctx.engine, offset_of(out, 16), size, 1)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkGetImageSubresourceLayout`.
///
/// Mip 0 is the only level with a mirror, and it is tightly packed, so the
/// answer is Vulkan's own `linear` layout.
pub(crate) fn handle_vk_get_image_subresource_layout(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let image = arg(ctx.engine, 1)?;
    let subresource = arg(ctx.engine, 2)?;
    let out = arg(ctx.engine, 3)?;
    let Some(record) = ctx.state.vulkan().images.get(&image) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    let (row_pitch, layer_size) = (record.row_pitch(), record.layer_size());
    let array_layers = record.array_layers;
    if !ctx.state.vulkan().devices.contains_key(&device) || out == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let layer = if subresource == 0 {
        0
    } else {
        // `VkImageSubresource`: sType(0) aspectMask(4) mipLevel(8)
        // arrayLayer(12).
        u32_at(ctx.engine, subresource, 12)?.min(array_layers.saturating_sub(1))
    };
    // `VkSubresourceLayout`: offset(0) size(8) rowPitch(16) arrayPitch(24)
    // depthPitch(32).
    super::write_u64(ctx.engine, out, u64::from(layer).saturating_mul(layer_size))?;
    super::write_u64(ctx.engine, offset_of(out, 8), layer_size)?;
    super::write_u64(ctx.engine, offset_of(out, 16), row_pitch)?;
    super::write_u64(ctx.engine, offset_of(out, 24), layer_size)?;
    super::write_u64(ctx.engine, offset_of(out, 32), layer_size)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkCreateImageView`.
pub(crate) fn handle_vk_create_image_view(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let create_info = arg(ctx.engine, 1)?;
    let view_out = arg(ctx.engine, 3)?;
    if create_info == 0 || view_out == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    // `VkImageViewCreateInfo`: sType(0) pNext(8) flags(16) image(24)
    // viewType(32) format(36). `sType` is `VK_STRUCTURE_TYPE_IMAGE_VIEW_CREATE_INFO`
    // (15).
    if u32_at(ctx.engine, create_info, 0)? != 15 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let image = u64_at(ctx.engine, create_info, 24)?;
    let view_type = u32_at(ctx.engine, create_info, 32)?;
    let format = u32_at(ctx.engine, create_info, 36)?;
    if !ctx.state.vulkan().images.contains_key(&image) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if !is_supported_format(format) {
        return finish_result(ctx, VK_ERROR_FORMAT_NOT_SUPPORTED);
    }
    let handle = ctx.state.vulkan().next_id();
    ctx.state.vulkan().image_views.insert(
        handle,
        ImageView {
            image,
            format,
            view_type,
        },
    );
    super::write_u64(ctx.engine, view_out, handle)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkDestroyImageView`.
pub(crate) fn handle_vk_destroy_image_view(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let view = arg(ctx.engine, 1)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    ctx.state.vulkan().image_views.remove(&view);
    finish_success(ctx)
}

// ── Handlers: samplers ─────────────────────────────────────────────────────

/// Handles `vulkan-1.dll!vkCreateSampler`.
pub(crate) fn handle_vk_create_sampler(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let create_info = arg(ctx.engine, 1)?;
    let sampler_out = arg(ctx.engine, 3)?;
    if create_info == 0 || sampler_out == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    // `VkSamplerCreateInfo`: sType(0) pNext(8) flags(16) magFilter(20)
    // minFilter(24) mipmapMode(28) addressModeU(32) addressModeV(36)
    // addressModeW(40) mipLodBias(44) anisotropyEnable(48) maxAnisotropy(52).
    // `sType` is `VK_STRUCTURE_TYPE_SAMPLER_CREATE_INFO` (31).
    if u32_at(ctx.engine, create_info, 0)? != 31 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let handle = ctx.state.vulkan().next_id();
    ctx.state.vulkan().samplers.insert(
        handle,
        Sampler {
            mag_filter: u32_at(ctx.engine, create_info, 20)?,
            min_filter: u32_at(ctx.engine, create_info, 24)?,
            address_mode_u: u32_at(ctx.engine, create_info, 32)?,
            max_anisotropy: u32_at(ctx.engine, create_info, 52)?,
        },
    );
    super::write_u64(ctx.engine, sampler_out, handle)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkDestroySampler`.
pub(crate) fn handle_vk_destroy_sampler(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let device = arg(ctx.engine, 0)?;
    let sampler = arg(ctx.engine, 1)?;
    if !ctx.state.vulkan().devices.contains_key(&device) {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    ctx.state.vulkan().samplers.remove(&sampler);
    finish_success(ctx)
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]
mod tests {
    use super::*;

    /// An allocation with no GPU is host memory; with one it is a shared Metal
    /// buffer. The assertions are the ones both must satisfy.
    #[test]
    fn a_memory_allocation_round_trips_a_range() {
        let mut allocation = DeviceMemory::allocate(
            64,
            0,
            #[cfg(target_os = "macos")]
            None,
        )
        .expect("allocation");
        assert_eq!(allocation.size, 64);
        assert_eq!(
            allocation.read_range(0, 64),
            Some(vec![0_u8; 64]),
            "a fresh allocation reads back zeros"
        );

        assert!(allocation.write_range(8, &[1, 2, 3, 4]));
        // `read_range(start, len)`: four bytes from offset 8.
        assert_eq!(allocation.read_range(8, 4), Some(vec![1, 2, 3, 4]));

        // A range past the end is refused, never clamped into the allocation.
        assert!(!allocation.write_range(62, &[1, 2, 3, 4]));
        assert_eq!(allocation.read_range(60, 12), None);
    }

    #[test]
    fn a_memory_allocation_needs_a_size() {
        assert!(
            DeviceMemory::allocate(
                0,
                0,
                #[cfg(target_os = "macos")]
                None,
            )
            .is_err(),
            "Vulkan requires a non-zero allocationSize"
        );
    }

    /// A buffer is a window into an allocation, and binding refuses a window that
    /// does not fit or is not aligned.
    #[test]
    fn a_buffer_binds_inside_its_allocation() {
        let mut state = super::super::VulkanState::default();
        let memory = state.next_id();
        state.memories.insert(
            memory,
            DeviceMemory::allocate(
                256,
                0,
                #[cfg(target_os = "macos")]
                None,
            )
            .expect("allocation"),
        );
        let buffer = state.next_id();
        state.buffers.insert(
            buffer,
            BufferObject {
                size: 64,
                usage: 0x20,
                memory: 0,
                offset: 0,
            },
        );

        assert_eq!(
            bind_buffer(
                &mut state,
                buffer,
                memory,
                MIN_STORAGE_BUFFER_OFFSET_ALIGNMENT
            ),
            VK_SUCCESS
        );
        assert_eq!(state.buffers[&buffer].memory, memory);
        // The window works: a write through the buffer reaches the allocation.
        assert!(write_buffer(&mut state, buffer, 4, &[7, 8]));
        assert_eq!(
            read_buffer(&state, buffer, 4, 2),
            Some(vec![7, 8]),
            "a buffer reads back what was written through it"
        );
        assert_eq!(
            read_buffer(&state, buffer, 63, 4),
            None,
            "a read past the buffer's own end is refused"
        );

        // Rebinding is an error, and so is a window past the allocation.
        assert_ne!(bind_buffer(&mut state, buffer, memory, 0), VK_SUCCESS);
        let second = state.next_id();
        state.buffers.insert(
            second,
            BufferObject {
                size: 128,
                usage: 0,
                memory: 0,
                offset: 0,
            },
        );
        assert_eq!(
            bind_buffer(&mut state, second, memory, 200),
            VK_ERROR_OUT_OF_DEVICE_MEMORY
        );
        assert_eq!(
            bind_buffer(&mut state, second, memory, 4),
            VK_ERROR_OUT_OF_DEVICE_MEMORY,
            "an unaligned offset is refused"
        );
    }

    /// A format this host cannot back is refused loudly rather than replaced by a
    /// plausible one.
    #[test]
    fn only_backed_formats_have_features() {
        assert!(is_supported_format(VK_FORMAT_B8G8R8A8_UNORM));
        assert!(is_supported_format(VK_FORMAT_R8G8B8A8_SRGB));
        assert_eq!(
            pixel_format(VK_FORMAT_B8G8R8A8_UNORM),
            Some(PixelFormatTag::Bgra8Unorm)
        );
        assert_eq!(pixel_format(0), None, "VK_FORMAT_UNDEFINED");
        assert_eq!(pixel_format(9999), None);
        assert_eq!(PixelFormatTag::Bc1Rgba.bytes_per_texel(), 8);
        assert_eq!(PixelFormatTag::Bc3Rgba.block_extent(), (4, 4));
        assert_eq!(PixelFormatTag::Rgba8Unorm.bytes_per_texel(), 4);
    }

    /// An image upload and read-back agree byte for byte, whatever the pitch the
    /// guest used for the rows.
    #[test]
    fn an_image_upload_round_trips_through_its_mirror() {
        let mut image = ImageObject {
            width: 4,
            height: 2,
            format: VK_FORMAT_B8G8R8A8_UNORM,
            mip_levels: 1,
            array_layers: 1,
            usage: 0,
            memory: 0,
            offset: 0,
            mirror: vec![0_u8; 4 * 2 * 4],
            #[cfg(target_os = "macos")]
            texture: None,
        };
        assert_eq!(image.row_pitch(), 16);
        assert_eq!(image.layer_size(), 32);

        // A pitch wider than the image's own rows: only the image's texels count.
        let mut rows = vec![0_u8; 20 * 2];
        rows[0..4].copy_from_slice(&[1, 2, 3, 4]);
        rows[20..24].copy_from_slice(&[5, 6, 7, 8]);
        assert!(upload_image(&mut image, 0, 0, 4, 1, 20, &rows));

        let mut out = vec![0_u8; 16];
        assert!(download_image(&image, 0, 0, 4, 1, 16, &mut out));
        assert_eq!(out[0..4], [1, 2, 3, 4]);
        // The second source row lands in the image's second row.
        let mut second = vec![0_u8; 16];
        assert!(download_image(&image, 0, 1, 4, 1, 16, &mut second));
        assert_eq!(second[0..4], [0, 0, 0, 0], "row 1 was never uploaded");
    }
}
