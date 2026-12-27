//! Textures and pixel formats.
//!
//! Everything Metal would otherwise trust is checked here: dimensions against
//! the Apple GPU limit, mip counts against the size of the base level, usage
//! against storage mode, and every CPU copy against the region of the mip level
//! it addresses.

use std::ffi::c_void;
use std::fmt;
use std::ops::{BitOr, Range};
use std::ptr::NonNull;

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_foundation::NSRange;
use objc2_metal::{
    MTLDevice, MTLOrigin, MTLPixelFormat, MTLRegion, MTLSize, MTLStorageMode, MTLTexture,
    MTLTextureDescriptor, MTLTextureSwizzle, MTLTextureSwizzleChannels, MTLTextureType,
    MTLTextureUsage,
};

use crate::device::Device;
use crate::error::{Error, Result, check_range};

/// The largest width or height a 2D texture may have on Apple Silicon.
///
/// The limit is Apple's: the *Metal Feature Set Tables* give a maximum 2D
/// texture dimension of 16384 for the Apple7 and later GPU families, which is
/// every Apple Silicon GPU.
pub const MAX_TEXTURE_DIMENSION_2D: u32 = 16384;

/// The largest width, height or depth a 3D texture may have on Apple Silicon.
pub const MAX_TEXTURE_DIMENSION_3D: u32 = 2048;

/// The largest array length a texture may have on Apple Silicon.
///
/// For a cube or cube-array texture this is the number of *faces*, six per cube.
pub const MAX_TEXTURE_ARRAY_LENGTH: u32 = 2048;

/// The largest sample count a multisampled 2D texture may use on Apple Silicon.
pub const MAX_SAMPLE_COUNT: u32 = 8;

/// Width and height in pixels of one block of a block-compressed format.
const BC_BLOCK: u32 = 4;

/// Faces in one cube of a cube or cube-array texture.
const CUBE_FACES: u32 = 6;

/// The pixel formats this crate supports.
///
/// The set is what a D3D9/11/12 and D2D1 front end can be asked for: the
/// renderable and samplable 8-bit layouts, the floating-point and integer
/// render targets those APIs expose, the BC1-BC7 compressed families a texture
/// upload can arrive in, and the depth and stencil planes of a depth buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PixelFormat {
    Bgra8Unorm,
    Rgba8Unorm,
    R8Unorm,
    B5G6R5Unorm,
    /// `RGBA8Unorm` decoded as sRGB on read and encoded on write.
    Rgba8UnormSrgb,
    /// `Bgra8Unorm` decoded as sRGB on read and encoded on write.
    Bgra8UnormSrgb,
    R16Float,
    Rg16Float,
    Rgba16Float,
    R32Float,
    Rg32Float,
    Rgba32Float,
    R8Uint,
    R8Sint,
    R16Uint,
    R16Sint,
    R32Uint,
    R32Sint,
    Rg32Uint,
    Rg32Sint,
    Rgba32Uint,
    Rgba32Sint,
    Rgb10a2Unorm,
    Rg11b10Float,
    Bc4RUnorm,
    Bc5RgUnorm,
    Bc6HFloat,
    Bc7RgbaUnorm,
    Bc7RgbaUnormSrgb,
    Depth16Unorm,
    Stencil8,
    Depth32Float,
    Depth32FloatStencil8,
    Bc1Rgba,
    Bc2Rgba,
    Bc3Rgba,
    R8Snorm,
    A8Unorm,
    R16Unorm,
    R16Snorm,
    Rg8Unorm,
    Rg8Snorm,
    Rg8Uint,
    Rg8Sint,
    Bgr5a1Unorm,
    /// 16-bit `ABGR` with alpha in the low bits, 4 bits each.
    Abgr4Unorm,
    /// 16-bit `ABGR` with a 1-bit alpha in the low bit.
    A1bgr5Unorm,
    /// The stencil plane of a `Depth32FloatStencil8` texture, for views only.
    X32Stencil8,
    Rg16Unorm,
    Rg16Snorm,
    Rg16Uint,
    Rg16Sint,
    Rgba8Snorm,
    Rgba8Uint,
    Rgba8Sint,
    Rgb10a2Uint,
    Rgb9e5Float,
    Rgba16Unorm,
    Rgba16Snorm,
    Rgba16Uint,
    Rgba16Sint,
    Bc1RgbaSrgb,
    Bc2RgbaSrgb,
    Bc3RgbaSrgb,
    Bc4RSnorm,
    Bc5RgSnorm,
    Bc6HUfloat,
}

impl PixelFormat {
    /// The matching Metal format.
    pub(crate) fn to_mtl(self) -> MTLPixelFormat {
        match self {
            Self::Bgra8Unorm => MTLPixelFormat::BGRA8Unorm,
            Self::Rgba8Unorm => MTLPixelFormat::RGBA8Unorm,
            Self::R8Unorm => MTLPixelFormat::R8Unorm,
            Self::B5G6R5Unorm => MTLPixelFormat::B5G6R5Unorm,
            Self::Rgba8UnormSrgb => MTLPixelFormat::RGBA8Unorm_sRGB,
            Self::Bgra8UnormSrgb => MTLPixelFormat::BGRA8Unorm_sRGB,
            Self::R16Float => MTLPixelFormat::R16Float,
            Self::Rg16Float => MTLPixelFormat::RG16Float,
            Self::Rgba16Float => MTLPixelFormat::RGBA16Float,
            Self::R32Float => MTLPixelFormat::R32Float,
            Self::Rg32Float => MTLPixelFormat::RG32Float,
            Self::Rgba32Float => MTLPixelFormat::RGBA32Float,
            Self::R8Uint => MTLPixelFormat::R8Uint,
            Self::R8Sint => MTLPixelFormat::R8Sint,
            Self::R16Uint => MTLPixelFormat::R16Uint,
            Self::R16Sint => MTLPixelFormat::R16Sint,
            Self::R32Uint => MTLPixelFormat::R32Uint,
            Self::R32Sint => MTLPixelFormat::R32Sint,
            Self::Rg32Uint => MTLPixelFormat::RG32Uint,
            Self::Rg32Sint => MTLPixelFormat::RG32Sint,
            Self::Rgba32Uint => MTLPixelFormat::RGBA32Uint,
            Self::Rgba32Sint => MTLPixelFormat::RGBA32Sint,
            Self::Rgb10a2Unorm => MTLPixelFormat::RGB10A2Unorm,
            Self::Rg11b10Float => MTLPixelFormat::RG11B10Float,
            Self::Bc4RUnorm => MTLPixelFormat::BC4_RUnorm,
            Self::Bc5RgUnorm => MTLPixelFormat::BC5_RGUnorm,
            Self::Bc6HFloat => MTLPixelFormat::BC6H_RGBFloat,
            Self::Bc7RgbaUnorm => MTLPixelFormat::BC7_RGBAUnorm,
            Self::Bc7RgbaUnormSrgb => MTLPixelFormat::BC7_RGBAUnorm_sRGB,
            Self::Depth16Unorm => MTLPixelFormat::Depth16Unorm,
            Self::Stencil8 => MTLPixelFormat::Stencil8,
            Self::Depth32Float => MTLPixelFormat::Depth32Float,
            Self::Depth32FloatStencil8 => MTLPixelFormat::Depth32Float_Stencil8,
            Self::Bc1Rgba => MTLPixelFormat::BC1_RGBA,
            Self::Bc2Rgba => MTLPixelFormat::BC2_RGBA,
            Self::Bc3Rgba => MTLPixelFormat::BC3_RGBA,
            Self::R8Snorm => MTLPixelFormat::R8Snorm,
            Self::A8Unorm => MTLPixelFormat::A8Unorm,
            Self::R16Unorm => MTLPixelFormat::R16Unorm,
            Self::R16Snorm => MTLPixelFormat::R16Snorm,
            Self::Rg8Unorm => MTLPixelFormat::RG8Unorm,
            Self::Rg8Snorm => MTLPixelFormat::RG8Snorm,
            Self::Rg8Uint => MTLPixelFormat::RG8Uint,
            Self::Rg8Sint => MTLPixelFormat::RG8Sint,
            Self::Bgr5a1Unorm => MTLPixelFormat::BGR5A1Unorm,
            Self::Abgr4Unorm => MTLPixelFormat::ABGR4Unorm,
            Self::A1bgr5Unorm => MTLPixelFormat::A1BGR5Unorm,
            Self::X32Stencil8 => MTLPixelFormat::X32_Stencil8,
            Self::Rg16Unorm => MTLPixelFormat::RG16Unorm,
            Self::Rg16Snorm => MTLPixelFormat::RG16Snorm,
            Self::Rg16Uint => MTLPixelFormat::RG16Uint,
            Self::Rg16Sint => MTLPixelFormat::RG16Sint,
            Self::Rgba8Snorm => MTLPixelFormat::RGBA8Snorm,
            Self::Rgba8Uint => MTLPixelFormat::RGBA8Uint,
            Self::Rgba8Sint => MTLPixelFormat::RGBA8Sint,
            Self::Rgb10a2Uint => MTLPixelFormat::RGB10A2Uint,
            Self::Rgb9e5Float => MTLPixelFormat::RGB9E5Float,
            Self::Rgba16Unorm => MTLPixelFormat::RGBA16Unorm,
            Self::Rgba16Snorm => MTLPixelFormat::RGBA16Snorm,
            Self::Rgba16Uint => MTLPixelFormat::RGBA16Uint,
            Self::Rgba16Sint => MTLPixelFormat::RGBA16Sint,
            Self::Bc1RgbaSrgb => MTLPixelFormat::BC1_RGBA_sRGB,
            Self::Bc2RgbaSrgb => MTLPixelFormat::BC2_RGBA_sRGB,
            Self::Bc3RgbaSrgb => MTLPixelFormat::BC3_RGBA_sRGB,
            Self::Bc4RSnorm => MTLPixelFormat::BC4_RSnorm,
            Self::Bc5RgSnorm => MTLPixelFormat::BC5_RGSnorm,
            Self::Bc6HUfloat => MTLPixelFormat::BC6H_RGBUfloat,
        }
    }

    /// Whether this is a depth (or depth+stencil) format.
    pub fn is_depth(self) -> bool {
        matches!(
            self,
            Self::Depth16Unorm | Self::Depth32Float | Self::Depth32FloatStencil8
        )
    }

    /// Whether this format has a stencil aspect.
    pub fn has_stencil(self) -> bool {
        matches!(self, Self::Stencil8 | Self::Depth32FloatStencil8)
    }

    /// Whether this is a stencil-only format.
    ///
    /// A stencil plane alone cannot be a depth attachment, and neither a
    /// stencil plane nor a depth plane can be a colour attachment.
    pub fn is_stencil_only(self) -> bool {
        matches!(self, Self::Stencil8)
    }

    /// Bytes in one pixel of an uncompressed format, `None` for a
    /// block-compressed one.
    ///
    /// `Depth32FloatStencil8` reports 4 because its depth plane is one 32-bit
    /// value per pixel; the 8-bit stencil is a separate aspect that a CPU copy
    /// of the combined format does not address.
    pub fn bytes_per_pixel(self) -> Option<u32> {
        match self {
            Self::R8Snorm | Self::A8Unorm => Some(1),
            Self::R16Unorm
            | Self::R16Snorm
            | Self::Rg8Unorm
            | Self::Rg8Snorm
            | Self::Rg8Uint
            | Self::Rg8Sint
            | Self::Bgr5a1Unorm
            | Self::Abgr4Unorm
            | Self::A1bgr5Unorm => Some(2),
            Self::Rg16Unorm
            | Self::Rg16Snorm
            | Self::Rg16Uint
            | Self::Rg16Sint
            | Self::Rgba8Snorm
            | Self::Rgba8Uint
            | Self::Rgba8Sint
            | Self::Rgb10a2Uint
            | Self::Rgb9e5Float => Some(4),
            Self::Rgba16Unorm | Self::Rgba16Snorm | Self::Rgba16Uint | Self::Rgba16Sint => Some(8),
            Self::Bgra8Unorm
            | Self::Rgba8Unorm
            | Self::Rgba8UnormSrgb
            | Self::Bgra8UnormSrgb
            | Self::Rgb10a2Unorm
            | Self::Rg11b10Float
            | Self::R32Float
            | Self::R32Uint
            | Self::R32Sint
            | Self::Rg16Float
            | Self::Depth32Float
            | Self::Depth32FloatStencil8
            | Self::X32Stencil8 => Some(4),
            Self::Rg32Float | Self::Rg32Uint | Self::Rg32Sint | Self::Rgba16Float => Some(8),
            Self::Rgba32Float | Self::Rgba32Uint | Self::Rgba32Sint => Some(16),
            Self::B5G6R5Unorm | Self::R16Float | Self::R16Uint | Self::R16Sint => Some(2),
            Self::Depth16Unorm => Some(2),
            Self::R8Unorm | Self::R8Uint | Self::R8Sint | Self::Stencil8 => Some(1),
            Self::Bc1Rgba
            | Self::Bc1RgbaSrgb
            | Self::Bc2RgbaSrgb
            | Self::Bc3RgbaSrgb
            | Self::Bc4RSnorm
            | Self::Bc5RgSnorm
            | Self::Bc6HUfloat
            | Self::Bc2Rgba
            | Self::Bc3Rgba
            | Self::Bc4RUnorm
            | Self::Bc5RgUnorm
            | Self::Bc6HFloat
            | Self::Bc7RgbaUnorm
            | Self::Bc7RgbaUnormSrgb => None,
        }
    }

    /// Bytes in one compressed block, `None` for an uncompressed format.
    pub fn bytes_per_block(self) -> Option<u32> {
        match self {
            Self::Bc1Rgba | Self::Bc1RgbaSrgb | Self::Bc4RUnorm | Self::Bc4RSnorm => Some(8),
            Self::Bc2RgbaSrgb | Self::Bc3RgbaSrgb | Self::Bc5RgSnorm | Self::Bc6HUfloat => Some(16),
            Self::Bc2Rgba
            | Self::Bc3Rgba
            | Self::Bc5RgUnorm
            | Self::Bc6HFloat
            | Self::Bc7RgbaUnorm
            | Self::Bc7RgbaUnormSrgb => Some(16),
            _ => None,
        }
    }

    /// Width and height in pixels of one compressed block, `None` for an
    /// uncompressed format.
    ///
    /// Every BC format this crate exposes uses 4x4 blocks.
    pub fn block_dimensions(self) -> Option<(u32, u32)> {
        match self {
            Self::Bc1Rgba
            | Self::Bc1RgbaSrgb
            | Self::Bc2RgbaSrgb
            | Self::Bc3RgbaSrgb
            | Self::Bc4RSnorm
            | Self::Bc5RgSnorm
            | Self::Bc6HUfloat
            | Self::Bc2Rgba
            | Self::Bc3Rgba
            | Self::Bc4RUnorm
            | Self::Bc5RgUnorm
            | Self::Bc6HFloat
            | Self::Bc7RgbaUnorm
            | Self::Bc7RgbaUnormSrgb => Some((BC_BLOCK, BC_BLOCK)),
            _ => None,
        }
    }

    /// Bytes one pixel of this format occupies, counting a pixel of a
    /// block-compressed format as one whole block.
    ///
    /// This is the figure a D3D or D2D front end needs to size an upload: a
    /// `4x4` texel BC1 page is 8 bytes on the wire, and Metal's block size is
    /// what a stride or a mip offset is computed from. Divide by
    /// [`Self::block_dimensions`] to get a per-pixel average for a compressed
    /// format; for an uncompressed one this *is* the per-pixel size.
    pub fn bytes_per_pixel_or_block(self) -> u32 {
        self.bytes_per_pixel()
            .or_else(|| self.bytes_per_block())
            .unwrap_or(0)
    }

    /// Whether pixels are stored as compressed blocks.
    pub fn is_compressed(self) -> bool {
        self.bytes_per_block().is_some()
    }

    /// The narrowest row Metal accepts for `width` pixels of this format.
    ///
    /// A compressed row is a whole number of blocks: `width` is rounded up to
    /// the block width and multiplied by the block size, so a 5-pixel-wide BC1
    /// row still costs 16 bytes.
    pub fn min_bytes_per_row(self, width: u32) -> u32 {
        self.row_layout(width, 1).0
    }

    /// Rows Metal reads or writes for a region `height` pixels tall: the pixel
    /// height itself, or the number of block rows for a block-compressed
    /// format, where a partial block still occupies a whole block row.
    pub fn row_count(self, height: u32) -> u32 {
        match self.block_dimensions() {
            Some((_, block_h)) => height.div_ceil(block_h),
            None => height,
        }
    }

    /// `(bytes per row, rows)` Metal reads or writes for a `width`×`height`
    /// region of this format.
    ///
    /// For compressed formats the width rounds up to the block width and the
    /// height to the block height, because a partial block still occupies a
    /// whole block in memory.
    fn row_layout(self, width: u32, height: u32) -> (u32, u32) {
        match (self.block_dimensions(), self.bytes_per_block()) {
            (Some((block_w, block_h)), Some(block_bytes)) => (
                width.div_ceil(block_w).saturating_mul(block_bytes),
                height.div_ceil(block_h),
            ),
            _ => (
                width.saturating_mul(self.bytes_per_pixel().unwrap_or(0)),
                height,
            ),
        }
    }
}

/// Where a texture's memory lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum StorageMode {
    /// CPU and GPU both address the same memory; CPU copies are allowed.
    Shared,
    /// GPU-only memory. Faster for anything the CPU does not read back.
    Private,
    /// On-chip memory that exists only while a render pass is open. The texture
    /// is unreadable and undefined between passes.
    Memoryless,
}

/// What a texture may be used for, as a bit set.
///
/// Hand-written rather than pulled from a bitflags crate: the four combinations
/// a D3D9/OpenGL-style renderer needs are all this crate will ever pass to
/// Metal. The bit values match `MTLTextureUsage` so the conversion is a widen.
/// What one channel of a texture view reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Swizzle {
    Zero,
    One,
    Red,
    Green,
    Blue,
    Alpha,
}

impl Swizzle {
    /// Every channel reads itself.
    pub const IDENTITY: [Self; 4] = [Self::Red, Self::Green, Self::Blue, Self::Alpha];

    fn to_mtl(self) -> MTLTextureSwizzle {
        match self {
            Self::Zero => MTLTextureSwizzle::Zero,
            Self::One => MTLTextureSwizzle::One,
            Self::Red => MTLTextureSwizzle::Red,
            Self::Green => MTLTextureSwizzle::Green,
            Self::Blue => MTLTextureSwizzle::Blue,
            Self::Alpha => MTLTextureSwizzle::Alpha,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct TextureUsage(u16);

impl TextureUsage {
    /// No usage declared. Metal validates this as "unknown" and infers it.
    pub const NONE: Self = Self(0);
    /// Read from a shader (texture sampling).
    pub const SHADER_READ: Self = Self(0x0001);
    /// Written from a shader (image store, compute write).
    pub const SHADER_WRITE: Self = Self(0x0002);
    /// Usable as a colour, depth or stencil render target.
    pub const RENDER_TARGET: Self = Self(0x0004);
    /// Usable as the source of a pixel-format view.
    pub const PIXEL_FORMAT_VIEW: Self = Self(0x0010);

    /// Atomic operations from a shader, on a 32-bit integer format. Left out
    /// before macOS 14, which does not know it.
    pub const SHADER_ATOMIC: Self = Self(0x0020);

    /// Whether every bit of `other` is present in `self`.
    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Whether no usage bit is set.
    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Add `other`'s bits to this set.
    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    /// The raw `MTLTextureUsage` bits.
    pub fn bits(self) -> u16 {
        self.0
    }

    /// The matching Metal bit set.
    pub(crate) fn to_mtl(self) -> MTLTextureUsage {
        let mut usage = MTLTextureUsage::from_bits_truncate(usize::from(self.0));
        if !objc2::available!(macos = 14.0) {
            usage.remove(MTLTextureUsage::ShaderAtomic);
        }
        usage
    }
}

impl BitOr for TextureUsage {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl fmt::Debug for TextureUsage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut names = Vec::new();
        for (flag, name) in [
            (Self::SHADER_READ, "SHADER_READ"),
            (Self::SHADER_WRITE, "SHADER_WRITE"),
            (Self::RENDER_TARGET, "RENDER_TARGET"),
            (Self::PIXEL_FORMAT_VIEW, "PIXEL_FORMAT_VIEW"),
        ] {
            if self.contains(flag) {
                names.push(name);
            }
        }
        if names.is_empty() {
            return f.write_str("TextureUsage(NONE)");
        }
        write!(f, "TextureUsage({})", names.join(" | "))
    }
}

/// The shape of a texture's storage: how many dimensions it has, and whether
/// the layers are an array or the six faces of a cube.
///
/// The variants mirror `MTLTextureType`. [`TextureDescriptor`] derives the type
/// from the sample count unless one is set explicitly, so a multisampled
/// texture never needs to say so twice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum TextureType {
    /// A one-dimensional image, one row high.
    D1,
    /// An array of one-dimensional images.
    D1Array,
    /// A two-dimensional image.
    D2,
    /// An array of two-dimensional images.
    D2Array,
    /// A two-dimensional image with several samples per pixel, for MSAA.
    D2Multisample,
    /// A three-dimensional image, addressed by width, height and depth.
    D3,
    /// Six square faces, addressed as one cube.
    Cube,
    /// A cube array: six square faces per element.
    CubeArray,
}

impl TextureType {
    /// The matching Metal texture type.
    pub(crate) fn to_mtl(self) -> MTLTextureType {
        match self {
            Self::D1 => MTLTextureType::Type1D,
            Self::D1Array => MTLTextureType::Type1DArray,
            Self::D2 => MTLTextureType::Type2D,
            Self::D2Array => MTLTextureType::Type2DArray,
            Self::D2Multisample => MTLTextureType::Type2DMultisample,
            Self::D3 => MTLTextureType::Type3D,
            Self::Cube => MTLTextureType::TypeCube,
            Self::CubeArray => MTLTextureType::TypeCubeArray,
        }
    }

    /// Whether every pixel holds several samples.
    pub fn is_multisample(self) -> bool {
        matches!(self, Self::D2Multisample)
    }

    /// Whether the texture has more than one array element per mip level.
    pub fn is_array(self) -> bool {
        matches!(
            self,
            Self::D1Array | Self::D2Array | Self::Cube | Self::CubeArray
        )
    }

    /// Whether the storage is a cube, whose elements are six faces.
    pub fn is_cube(self) -> bool {
        matches!(self, Self::Cube | Self::CubeArray)
    }

    /// Faces in one array element: six for a cube, one otherwise.
    pub fn faces_per_element(self) -> u32 {
        if self.is_cube() { CUBE_FACES } else { 1 }
    }
}

/// Everything [`Texture::new`] needs, with the checks that keep the numbers
/// inside what Metal accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextureDescriptor {
    width: u32,
    height: u32,
    depth: u32,
    array_length: u32,
    mip_levels: u32,
    format: PixelFormat,
    storage: StorageMode,
    usage: TextureUsage,
    sample_count: u32,
    /// `None` means "derive from the sample count": `D2Multisample` above one
    /// sample, plain `D2` at one.
    texture_type: Option<TextureType>,
}

impl TextureDescriptor {
    /// A single-level, single-sample, shared-storage texture readable from a
    /// shader.
    pub fn new(width: u32, height: u32, format: PixelFormat) -> Self {
        Self {
            width,
            height,
            depth: 1,
            array_length: 1,
            mip_levels: 1,
            format,
            storage: StorageMode::Shared,
            usage: TextureUsage::SHADER_READ,
            sample_count: 1,
            texture_type: None,
        }
    }

    /// The shape of the texture, instead of the one derived from the sample
    /// count. A cube needs an [`Self::with_array_length`] that is a multiple of
    /// six, and a multisampled texture needs [`TextureType::D2Multisample`].
    pub fn with_texture_type(mut self, texture_type: TextureType) -> Self {
        self.texture_type = Some(texture_type);
        self
    }

    /// Depth in pixels; only a [`TextureType::D3`] texture may exceed 1.
    pub fn with_depth(mut self, depth: u32) -> Self {
        self.depth = depth;
        self
    }

    /// Array elements, or cube faces for a cube texture.
    pub fn with_array_length(mut self, array_length: u32) -> Self {
        self.array_length = array_length;
        self
    }

    /// Number of mip levels, including the base level.
    pub fn with_mip_levels(mut self, mip_levels: u32) -> Self {
        self.mip_levels = mip_levels;
        self
    }

    /// Where the texture's memory lives.
    pub fn with_storage_mode(mut self, storage: StorageMode) -> Self {
        self.storage = storage;
        self
    }

    /// What the texture may be used for.
    pub fn with_usage(mut self, usage: TextureUsage) -> Self {
        self.usage = usage;
        self
    }

    /// Samples per pixel; 1 for a non-multisampled texture.
    pub fn with_sample_count(mut self, sample_count: u32) -> Self {
        self.sample_count = sample_count;
        self
    }

    /// Width in pixels of mip level 0.
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Height in pixels of mip level 0.
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Depth in pixels: 1 unless the texture is a [`TextureType::D3`].
    pub fn depth(&self) -> u32 {
        self.depth
    }

    /// Array elements, or cube faces for a cube texture.
    pub fn array_length(&self) -> u32 {
        self.array_length
    }

    /// The shape the texture is created with: the one set by
    /// [`Self::with_texture_type`], or the one the sample count implies.
    pub fn texture_type(&self) -> TextureType {
        self.texture_type.unwrap_or(if self.sample_count > 1 {
            TextureType::D2Multisample
        } else {
            TextureType::D2
        })
    }

    /// Number of mip levels.
    pub fn mip_levels(&self) -> u32 {
        self.mip_levels
    }

    /// Pixel format.
    pub fn format(&self) -> PixelFormat {
        self.format
    }

    /// Where the texture's memory lives.
    pub fn storage_mode(&self) -> StorageMode {
        self.storage
    }

    /// Declared usage bits.
    pub fn usage(&self) -> TextureUsage {
        self.usage
    }

    /// Samples per pixel.
    pub fn sample_count(&self) -> u32 {
        self.sample_count
    }

    /// Check every field against Metal's documented limits.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] for a combination Metal would reject or
    /// silently mis-handle, [`Error::Unsupported`] for a size above what Apple
    /// Silicon GPUs accept.
    pub fn validate(&self) -> Result<()> {
        if self.width == 0 || self.height == 0 {
            return Err(Error::InvalidArgument(
                "texture width and height must be at least 1",
            ));
        }
        if self.width > MAX_TEXTURE_DIMENSION_2D || self.height > MAX_TEXTURE_DIMENSION_2D {
            return Err(Error::Unsupported(
                "2D texture dimension exceeds the Apple GPU limit of 16384",
            ));
        }
        let texture_type = self.texture_type();
        if texture_type.is_multisample() != (self.sample_count > 1) {
            return Err(Error::InvalidArgument(
                "D2Multisample is the only multisampled type and needs a sample count above 1",
            ));
        }
        if self.array_length == 0 || self.array_length > MAX_TEXTURE_ARRAY_LENGTH {
            return Err(Error::Unsupported("texture array length must be 1..=2048"));
        }
        if !texture_type.is_array() && self.array_length != 1 {
            return Err(Error::InvalidArgument(
                "a non-array texture has exactly one array element",
            ));
        }
        if texture_type.is_cube() {
            if self.width != self.height {
                return Err(Error::InvalidArgument("cube textures must be square"));
            }
            if !self.array_length.is_multiple_of(CUBE_FACES) {
                return Err(Error::InvalidArgument(
                    "a cube texture's array length counts faces, six per cube",
                ));
            }
        }
        if matches!(texture_type, TextureType::D1 | TextureType::D1Array) && self.height != 1 {
            return Err(Error::InvalidArgument(
                "a one-dimensional texture is exactly one pixel high",
            ));
        }
        if texture_type == TextureType::D3 {
            if self.width > MAX_TEXTURE_DIMENSION_3D || self.height > MAX_TEXTURE_DIMENSION_3D {
                return Err(Error::Unsupported(
                    "3D texture width and height are limited to 2048 on Apple Silicon",
                ));
            }
            if self.depth == 0 || self.depth > MAX_TEXTURE_DIMENSION_3D {
                return Err(Error::Unsupported(
                    "3D texture depth must be 1..=2048 on Apple Silicon",
                ));
            }
        } else if self.depth != 1 {
            return Err(Error::InvalidArgument(
                "only a 3D texture has a depth above 1",
            ));
        }
        if self.sample_count == 0
            || self.sample_count > MAX_SAMPLE_COUNT
            || !self.sample_count.is_power_of_two()
        {
            return Err(Error::InvalidArgument(
                "texture sample count must be 1, 2, 4 or 8",
            ));
        }
        let levels = max_mip_levels(self.width, self.height);
        if self.mip_levels == 0 || self.mip_levels > levels {
            return Err(Error::InvalidArgument(
                "mip level count exceeds floor(log2(max(width, height))) + 1",
            ));
        }
        if self.format.is_depth() && !self.usage.contains(TextureUsage::RENDER_TARGET) {
            return Err(Error::InvalidArgument(
                "depth and stencil formats need RENDER_TARGET usage",
            ));
        }
        if self.storage == StorageMode::Memoryless {
            if !self.usage.contains(TextureUsage::RENDER_TARGET) {
                return Err(Error::InvalidArgument(
                    "memoryless textures must be render targets",
                ));
            }
            if self.usage.contains(TextureUsage::SHADER_READ) {
                return Err(Error::InvalidArgument(
                    "memoryless textures cannot be shader-read",
                ));
            }
        }
        if self.format.is_compressed() {
            if self.storage == StorageMode::Memoryless {
                return Err(Error::InvalidArgument(
                    "block-compressed textures need shared or private storage",
                ));
            }
            if self.sample_count > 1 {
                return Err(Error::InvalidArgument(
                    "block-compressed textures cannot be multisampled",
                ));
            }
        }
        if self.sample_count > 1 {
            if self.mip_levels != 1 {
                return Err(Error::InvalidArgument(
                    "multisampled textures have exactly one mip level",
                ));
            }
            if self.storage == StorageMode::Shared {
                return Err(Error::InvalidArgument(
                    "multisampled textures cannot use shared storage",
                ));
            }
        }
        Ok(())
    }
}

/// The largest mip level count `width`×`height` supports:
/// `floor(log2(max(width, height))) + 1`.
fn max_mip_levels(width: u32, height: u32) -> u32 {
    let largest = width.max(height);
    u32::BITS - largest.leading_zeros()
}

/// `value` rounded up to the next multiple of `multiple`.
fn round_up(value: u32, multiple: u32) -> u32 {
    if multiple <= 1 {
        return value;
    }
    value.div_ceil(multiple).saturating_mul(multiple)
}

/// A `u32` as Metal's `NSUInteger`.
///
/// `usize` is 64-bit on every Apple target, so this cannot fail there; the
/// checked conversion keeps a 32-bit target from truncating silently.
fn ns(value: u32) -> Result<usize> {
    usize::try_from(value).map_err(|_| Error::Unsupported("value does not fit in NSUInteger"))
}

/// A GPU texture. Size, format and usage are cached so bounds checks and
/// attachment validation need no Metal call.
pub struct Texture {
    pub(crate) raw: Retained<ProtocolObject<dyn MTLTexture>>,
    pub(crate) width: u32,
    pub(crate) height: u32,
    /// Depth in pixels of the base level: 1 unless the texture is 3D.
    pub(crate) depth: u32,
    /// Array elements, or cube faces, of the base level.
    pub(crate) array_length: u32,
    pub(crate) format: PixelFormat,
    pub(crate) mip_levels: u32,
    /// The shape the texture was created with, or the shape of the level and
    /// slice range a view addresses.
    pub(crate) texture_type: TextureType,
    /// Cached so CPU access to a GPU-only texture is rejected without asking
    /// Metal.
    pub(crate) storage: StorageMode,
    /// Cached so a render pass learns the sample count without a live
    /// `sampleCount` call.
    pub(crate) sample_count: u32,
    /// Cached so a render target can be checked for `RENDER_TARGET` usage
    /// before Metal sees it.
    pub(crate) usage: TextureUsage,
}

impl Texture {
    /// Create the texture `desc` describes.
    ///
    /// # Errors
    ///
    /// Whatever [`TextureDescriptor::validate`] reports, or
    /// [`Error::Creation`] when Metal refuses the descriptor anyway.
    /// Build a validated `MTLTextureDescriptor` for sibling modules (such as `heap`).
    #[expect(
        unsafe_code,
        reason = "MTLTextureDescriptor's dimension setters are unsafe in objc2-metal; the values they receive are validated above"
    )]
    pub(crate) fn build_mtl_descriptor(
        desc: &TextureDescriptor,
    ) -> Result<Retained<MTLTextureDescriptor>> {
        desc.validate()?;
        let raw_desc = MTLTextureDescriptor::new();
        raw_desc.setTextureType(desc.texture_type().to_mtl());
        raw_desc.setPixelFormat(desc.format.to_mtl());
        raw_desc.setStorageMode(mtl_storage(desc.storage));
        raw_desc.setUsage(desc.usage.to_mtl());
        // SAFETY: `validate` bounded every value to what Metal documents:
        // dimensions 1..=16384 for 2D and 1..=2048 for 3D, depth 1..=2048,
        // array length 1..=2048, mip levels <=
        // floor(log2(max(width, height))) + 1, a sample count in {1, 2, 4, 8}.
        unsafe {
            raw_desc.setWidth(ns(desc.width)?);
            raw_desc.setHeight(ns(desc.height)?);
            raw_desc.setDepth(ns(desc.depth)?);
            raw_desc.setArrayLength(ns(desc.array_length)?);
            raw_desc.setMipmapLevelCount(ns(desc.mip_levels)?);
            raw_desc.setSampleCount(ns(desc.sample_count)?);
        }
        Ok(raw_desc)
    }

    /// Wrap an already-created `MTLTexture` whose properties match `desc`.
    ///
    /// `desc` must describe the texture Metal actually created, or the checks
    /// built on the cached numbers protect nothing. Sibling modules call this
    /// after `newTextureWithDescriptor` and after
    /// `newTextureWithDescriptor_iosurface_plane`, which are the only other ways
    /// to obtain one.
    pub(crate) fn wrap(
        raw: Retained<ProtocolObject<dyn MTLTexture>>,
        desc: &TextureDescriptor,
    ) -> Self {
        Self {
            raw,
            width: desc.width,
            height: desc.height,
            depth: desc.depth,
            array_length: desc.array_length,
            format: desc.format,
            mip_levels: desc.mip_levels,
            texture_type: desc.texture_type(),
            storage: desc.storage,
            sample_count: desc.sample_count,
            usage: desc.usage,
        }
    }

    pub fn new(device: &Device, desc: &TextureDescriptor) -> Result<Self> {
        let raw_desc = Self::build_mtl_descriptor(desc)?;
        let raw = device
            .raw()
            .newTextureWithDescriptor(&raw_desc)
            .ok_or(Error::Creation("texture"))?;
        Ok(Self::wrap(raw, desc))
    }

    /// The underlying Metal object, for sibling modules.
    pub(crate) fn raw(&self) -> &ProtocolObject<dyn MTLTexture> {
        &self.raw
    }

    /// The 8 bytes that stand for this texture in an argument buffer. The
    /// encoder must also be told of it: [`crate::render::RenderEncoder::use_texture`].
    pub fn gpu_resource_id(&self) -> u64 {
        self.raw.gpuResourceID().to_raw()
    }

    /// Width in pixels of mip level 0.
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Height in pixels of mip level 0.
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Depth in pixels of mip level 0: 1 unless the texture is 3D.
    pub fn depth(&self) -> u32 {
        self.depth
    }

    /// Array elements, or cube faces, of mip level 0.
    pub fn array_length(&self) -> u32 {
        self.array_length
    }

    /// How the texture's storage is shaped.
    ///
    /// For a view built by [`Texture::new_texture_view_range`] this is the type
    /// the view was asked for, and [`Texture::array_length`] the number of
    /// slices it addresses.
    pub fn texture_type(&self) -> TextureType {
        self.texture_type
    }

    /// Pixel format.
    pub fn pixel_format(&self) -> PixelFormat {
        self.format
    }

    /// Number of mip levels.
    pub fn mip_levels(&self) -> u32 {
        self.mip_levels
    }

    /// Where this texture's memory lives.
    pub fn storage_mode(&self) -> StorageMode {
        self.storage
    }

    /// Samples per pixel: 1 for a non-multisampled texture.
    pub fn sample_count(&self) -> u32 {
        self.sample_count
    }

    /// The usage bits the texture was created with.
    ///
    /// A render pass rejects an attachment whose texture does not carry
    /// [`TextureUsage::RENDER_TARGET`], because Metal otherwise answers the
    /// mismatch by aborting the process.
    pub fn usage(&self) -> TextureUsage {
        self.usage
    }

    /// A second view of this texture's storage, read through `pixel_format`.
    ///
    /// The view shares the same memory, mip levels, sample count and usage; only
    /// the format the GPU decodes it with changes, which is what lets one
    /// allocation be sampled as, say, `Rgba8Unorm` and rendered as
    /// `Bgra8Unorm`. Metal only takes a view from a texture that was created
    /// with [`TextureUsage::PIXEL_FORMAT_VIEW`], which is checked here.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when the texture was not created with
    /// `PIXEL_FORMAT_VIEW` usage, and [`Error::Creation`] when Metal rejects the
    /// pair as incompatible.
    pub fn new_texture_view(&self, pixel_format: PixelFormat) -> Result<Self> {
        if !self.usage.contains(TextureUsage::PIXEL_FORMAT_VIEW) {
            return Err(Error::InvalidArgument(
                "texture was not created with PIXEL_FORMAT_VIEW usage",
            ));
        }
        let raw = self
            .raw
            .newTextureViewWithPixelFormat(pixel_format.to_mtl())
            .ok_or(Error::Creation("texture view"))?;
        Ok(Self {
            raw,
            width: self.width,
            height: self.height,
            depth: self.depth,
            array_length: self.array_length,
            format: pixel_format,
            mip_levels: self.mip_levels,
            texture_type: self.texture_type,
            storage: self.storage,
            sample_count: self.sample_count,
            usage: self.usage,
        })
    }

    /// A view over `mip_range` and `slice_range` of this texture, read through
    /// `format` and shaped as `texture_type`.
    ///
    /// This is the subresource view a D3D11 SRV or RTV needs: a texture array
    /// element, a mip tail, a single cube face, or a 2D view of one slice of a
    /// 3D texture. `mip_range` is `start..end` in mip levels and `slice_range`
    /// is `start..end` in array slices, which for a cube is in faces (six per
    /// cube). Both are half-open and must be non-empty and inside the texture.
    ///
    /// The view's own mip level 0 is source level `mip_range.start`, so its
    /// [`Texture::width`] and [`Texture::height`] are that level's dimensions.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when `format` is not the texture's and it was
    /// not created with [`TextureUsage::PIXEL_FORMAT_VIEW`], either range is empty or out of
    /// bounds, the slice count is not a whole number of cubes for a cube type,
    /// or the multisample type does not match the texture's sample count; and
    /// [`Error::Creation`] when Metal rejects the combination.
    pub fn new_texture_view_range(
        &self,
        format: PixelFormat,
        texture_type: TextureType,
        mip_range: Range<u32>,
        slice_range: Range<u32>,
    ) -> Result<Self> {
        self.new_swizzled_view(
            format,
            texture_type,
            mip_range,
            slice_range,
            Swizzle::IDENTITY,
        )
    }

    /// [`Self::new_texture_view_range`], with what each channel of the view
    /// reads. A render pass ignores the swizzle.
    ///
    /// # Errors
    ///
    /// As [`Self::new_texture_view_range`].
    #[expect(
        unsafe_code,
        reason = "newTextureViewWithPixelFormat:textureType:levels:slices:swizzle: is unsafe in objc2-metal; both ranges are validated before the call"
    )]
    pub fn new_swizzled_view(
        &self,
        format: PixelFormat,
        texture_type: TextureType,
        mip_range: Range<u32>,
        slice_range: Range<u32>,
        swizzle: [Swizzle; 4],
    ) -> Result<Self> {
        if format != self.format && !self.usage.contains(TextureUsage::PIXEL_FORMAT_VIEW) {
            return Err(Error::InvalidArgument(
                "texture was not created with PIXEL_FORMAT_VIEW usage",
            ));
        }
        if mip_range.start >= mip_range.end || mip_range.end > self.mip_levels {
            return Err(Error::InvalidArgument(
                "texture view mip range is empty or out of bounds",
            ));
        }
        if slice_range.start >= slice_range.end || slice_range.end > self.array_length {
            return Err(Error::InvalidArgument(
                "texture view slice range is empty or out of bounds",
            ));
        }
        let slices = slice_range.end - slice_range.start;
        if texture_type.is_cube() && !slices.is_multiple_of(CUBE_FACES) {
            return Err(Error::InvalidArgument(
                "a cube view's slice range counts faces, six per cube",
            ));
        }
        if texture_type.is_multisample() != (self.sample_count > 1) {
            return Err(Error::InvalidArgument(
                "texture view type does not match the texture's sample count",
            ));
        }
        if (texture_type == TextureType::D3) != (self.texture_type == TextureType::D3) {
            return Err(Error::InvalidArgument(
                "only a 3D view can be made of a 3D texture, and of no other",
            ));
        }
        let levels = mip_range.end - mip_range.start;
        let (width, height) =
            self.mip_dimensions(mip_range.start)
                .ok_or(Error::InvalidArgument(
                    "texture view mip range starts past the last level",
                ))?;
        let level_range = NSRange {
            location: ns(mip_range.start)?,
            length: ns(levels)?,
        };
        let slice_ns_range = NSRange {
            location: ns(slice_range.start)?,
            length: ns(slices)?,
        };
        let [red, green, blue, alpha] = swizzle.map(Swizzle::to_mtl);
        // SAFETY: `newTextureViewWithPixelFormat:textureType:levels:slices:swizzle:`
        // is unsafe in objc2-metal. Both ranges were checked to be non-empty and
        // inside this texture's level count and array length, which is exactly
        // what Metal requires of them, and the type/format pair came from the
        // caller rather than from a raw integer.
        let raw = unsafe {
            self.raw
                .newTextureViewWithPixelFormat_textureType_levels_slices_swizzle(
                    format.to_mtl(),
                    texture_type.to_mtl(),
                    level_range,
                    slice_ns_range,
                    MTLTextureSwizzleChannels {
                        red,
                        green,
                        blue,
                        alpha,
                    },
                )
        }
        .ok_or(Error::Creation("texture view"))?;
        Ok(Self {
            raw,
            width,
            height,
            depth: if texture_type == TextureType::D3 {
                self.depth
            } else {
                1
            },
            array_length: slices,
            format,
            mip_levels: levels,
            texture_type,
            storage: self.storage,
            sample_count: self.sample_count,
            usage: self.usage,
        })
    }

    /// Whether the CPU can read and write this texture.
    pub fn is_cpu_visible(&self) -> bool {
        self.storage == StorageMode::Shared
    }

    /// Width and height in pixels of mip level `mip`, or `None` when the level
    /// does not exist.
    ///
    /// Each level is half the previous one, rounded down, never smaller than 1.
    pub fn mip_dimensions(&self, mip: u32) -> Option<(u32, u32)> {
        if mip >= self.mip_levels {
            return None;
        }
        Some(((self.width >> mip).max(1), (self.height >> mip).max(1)))
    }

    /// Copy `bytes` into a region of mip level `mip`.
    ///
    /// `bytes_per_row` is the distance between the start of consecutive rows in
    /// `bytes`; it may exceed the format minimum. For a block-compressed format
    /// it is the distance between block rows, and `x`, `y`, `width` and
    /// `height` are in pixels with `x` and `y` on a block boundary.
    ///
    /// # Errors
    ///
    /// [`Error::OutOfBounds`] when the region leaves its mip level or the slice
    /// is too short for `bytes_per_row` rows, [`Error::InvalidArgument`] when
    /// the texture is not shared-storage, the row stride is below the format
    /// minimum, or a compressed region starts mid-block.
    #[expect(
        clippy::too_many_arguments,
        reason = "the argument list is the region Metal's replaceRegion takes"
    )]
    #[expect(
        unsafe_code,
        reason = "MTLTexture::replaceRegion is unsafe in objc2-metal; the region and slice are validated before the call"
    )]
    pub fn replace_region(
        &self,
        mip: u32,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        bytes: &[u8],
        bytes_per_row: u32,
    ) -> Result<()> {
        let region = self.check_region(
            "texture upload",
            mip,
            x,
            y,
            width,
            height,
            bytes_per_row,
            bytes.len(),
        )?;
        let Some(source) = NonNull::new(bytes.as_ptr().cast_mut().cast::<c_void>()) else {
            return Err(Error::InvalidArgument("texture upload buffer is empty"));
        };
        let level = ns(mip)?;
        let stride = ns(bytes_per_row)?;
        // SAFETY: `check_region` bounded the whole region to mip `level` and
        // proved `bytes` holds `stride * rows` readable bytes, which is exactly
        // the range `replaceRegion` copies from.
        unsafe {
            self.raw
                .replaceRegion_mipmapLevel_withBytes_bytesPerRow(region, level, source, stride);
        }
        Ok(())
    }

    /// Copy a region of mip level `mip` into `bytes`, using `bytes_per_row` as
    /// the distance between consecutive rows of `bytes`.
    ///
    /// # Errors
    ///
    /// As [`Texture::replace_region`], with the same region rules.
    #[expect(
        clippy::too_many_arguments,
        reason = "the argument list is the region Metal's getBytes takes"
    )]
    #[expect(
        unsafe_code,
        reason = "MTLTexture::getBytes is unsafe in objc2-metal; the region and slice are validated before the call"
    )]
    pub fn get_bytes(
        &self,
        mip: u32,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        bytes: &mut [u8],
        bytes_per_row: u32,
    ) -> Result<()> {
        let region = self.check_region(
            "texture readback",
            mip,
            x,
            y,
            width,
            height,
            bytes_per_row,
            bytes.len(),
        )?;
        let Some(destination) = NonNull::new(bytes.as_mut_ptr().cast::<c_void>()) else {
            return Err(Error::InvalidArgument("texture readback buffer is empty"));
        };
        let level = ns(mip)?;
        let stride = ns(bytes_per_row)?;
        // SAFETY: `check_region` bounded the whole region to mip `level` and
        // proved `bytes` holds `stride * rows` writable bytes, which is exactly
        // the range `getBytes` writes.
        unsafe {
            self.raw.getBytes_bytesPerRow_fromRegion_mipmapLevel(
                destination,
                stride,
                region,
                level,
            );
        }
        Ok(())
    }

    /// Validate a CPU copy region and describe it the way Metal wants it.
    ///
    /// Checks storage mode, the mip level, both region axes, the row stride and
    /// the slice length, so the caller can hand the region straight to Metal.
    #[expect(
        clippy::too_many_arguments,
        reason = "a texture region is six scalars by definition, the same way Metal's own copy methods take them"
    )]
    fn check_region(
        &self,
        what: &'static str,
        mip: u32,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        bytes_per_row: u32,
        byte_len: usize,
    ) -> Result<MTLRegion> {
        if !self.is_cpu_visible() {
            return Err(Error::InvalidArgument(
                "only shared-storage textures are CPU-visible",
            ));
        }
        let Some((mip_width, mip_height)) = self.mip_dimensions(mip) else {
            return Err(Error::OutOfBounds {
                what: "texture mip level",
                start: u64::from(mip),
                len: 1,
                limit: u64::from(self.mip_levels),
            });
        };
        if width == 0 || height == 0 {
            return Err(Error::InvalidArgument(
                "texture region must be at least 1x1",
            ));
        }
        // A compressed region covers whole blocks, so a level whose size is not
        // a multiple of the block size is addressed up to its covering blocks.
        let (limit_width, limit_height, width, height) = match self.format.block_dimensions() {
            Some((block_w, block_h)) => {
                if !x.is_multiple_of(block_w) || !y.is_multiple_of(block_h) {
                    return Err(Error::InvalidArgument(
                        "compressed texture regions must start on a block boundary",
                    ));
                }
                (
                    round_up(mip_width, block_w),
                    round_up(mip_height, block_h),
                    round_up(width, block_w),
                    round_up(height, block_h),
                )
            }
            None => (mip_width, mip_height, width, height),
        };
        check_range(
            "texture region x",
            u64::from(x),
            u64::from(width),
            u64::from(limit_width),
        )?;
        check_range(
            "texture region y",
            u64::from(y),
            u64::from(height),
            u64::from(limit_height),
        )?;
        let row_bytes = self.format.min_bytes_per_row(width);
        if bytes_per_row < row_bytes {
            return Err(Error::InvalidArgument(
                "bytes per row is below the format minimum for the region width",
            ));
        }
        let rows = self.format.row_layout(width, height).1;
        let needed = u64::from(bytes_per_row).saturating_mul(u64::from(rows));
        check_range(what, 0, needed, u64::try_from(byte_len).unwrap_or(u64::MAX))?;
        Ok(MTLRegion {
            origin: MTLOrigin {
                x: ns(x)?,
                y: ns(y)?,
                z: 0,
            },
            size: MTLSize {
                width: ns(width)?,
                height: ns(height)?,
                depth: 1,
            },
        })
    }
}

/// The Metal storage mode matching `storage`.
fn mtl_storage(storage: StorageMode) -> MTLStorageMode {
    match storage {
        StorageMode::Shared => MTLStorageMode::Shared,
        StorageMode::Private => MTLStorageMode::Private,
        StorageMode::Memoryless => MTLStorageMode::Memoryless,
    }
}

#[expect(
    unsafe_code,
    reason = "objc2-metal's protocol objects carry no Send, so the documented thread safety of MTLTexture has to be asserted here"
)]
// SAFETY: Apple documents `MTLTexture` as safe to use from any thread, and this
// type is a retained handle plus plain cached numbers — no interior mutability
// of its own. Moving one between threads moves a reference count.
unsafe impl Send for Texture {}

#[expect(
    unsafe_code,
    reason = "objc2-metal's protocol objects carry no Sync, so the documented thread safety of MTLTexture has to be asserted here"
)]
// SAFETY: as above. Every method takes `&self` and either reads the cached
// numbers or calls a documented thread-safe Metal method.
unsafe impl Sync for Texture {}

impl fmt::Debug for Texture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Texture")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("depth", &self.depth)
            .field("array_length", &self.array_length)
            .field("texture_type", &self.texture_type)
            .field("format", &self.format)
            .field("mip_levels", &self.mip_levels)
            .field("storage", &self.storage)
            .field("sample_count", &self.sample_count)
            .field("usage", &self.usage)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The system device, or `None` on a machine without Metal so the test can
    /// skip instead of failing.
    fn device() -> Option<Device> {
        Device::system_default().ok()
    }

    #[test]
    fn width_and_height_stay_inside_the_apple_gpu_limit() {
        for (width, height) in [(0, 4), (4, 0)] {
            assert!(
                matches!(
                    TextureDescriptor::new(width, height, PixelFormat::Bgra8Unorm).validate(),
                    Err(Error::InvalidArgument(_))
                ),
                "{width}x{height} has no pixels"
            );
        }
        assert!(matches!(
            TextureDescriptor::new(MAX_TEXTURE_DIMENSION_2D + 1, 4, PixelFormat::Bgra8Unorm)
                .validate(),
            Err(Error::Unsupported(_))
        ));
        assert!(
            TextureDescriptor::new(MAX_TEXTURE_DIMENSION_2D, 4, PixelFormat::Bgra8Unorm)
                .validate()
                .is_ok()
        );
    }

    #[test]
    fn mip_levels_are_capped_by_the_base_size() {
        let levels = |count: u32| {
            TextureDescriptor::new(64, 32, PixelFormat::Bgra8Unorm)
                .with_mip_levels(count)
                .validate()
        };
        // 64x32 supports floor(log2(64)) + 1 = 7 levels.
        assert!(levels(1).is_ok());
        assert!(levels(7).is_ok());
        assert!(matches!(levels(8), Err(Error::InvalidArgument(_))));
        assert!(matches!(levels(0), Err(Error::InvalidArgument(_))));
    }

    #[test]
    fn memoryless_needs_a_render_target_and_no_shader_read() {
        let memoryless = |usage: TextureUsage| {
            TextureDescriptor::new(16, 16, PixelFormat::Bgra8Unorm)
                .with_storage_mode(StorageMode::Memoryless)
                .with_usage(usage)
                .validate()
        };
        assert!(matches!(
            memoryless(TextureUsage::SHADER_READ | TextureUsage::RENDER_TARGET),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            memoryless(TextureUsage::SHADER_WRITE),
            Err(Error::InvalidArgument(_))
        ));
        assert!(memoryless(TextureUsage::RENDER_TARGET).is_ok());
    }

    #[test]
    fn depth_formats_need_render_target_usage() {
        let depth = |usage: TextureUsage| {
            TextureDescriptor::new(16, 16, PixelFormat::Depth32Float)
                .with_usage(usage)
                .validate()
        };
        assert!(matches!(
            depth(TextureUsage::SHADER_READ),
            Err(Error::InvalidArgument(_))
        ));
        assert!(depth(TextureUsage::RENDER_TARGET).is_ok());
        assert!(matches!(
            TextureDescriptor::new(16, 16, PixelFormat::Depth32FloatStencil8)
                .with_usage(TextureUsage::SHADER_WRITE)
                .validate(),
            Err(Error::InvalidArgument(_))
        ));
    }

    #[test]
    fn sample_counts_are_restricted_to_the_apple_set() {
        let samples = |count: u32| {
            TextureDescriptor::new(16, 16, PixelFormat::Bgra8Unorm)
                .with_storage_mode(StorageMode::Private)
                .with_usage(TextureUsage::RENDER_TARGET)
                .with_sample_count(count)
                .validate()
        };
        assert!(samples(1).is_ok());
        assert!(samples(2).is_ok());
        assert!(samples(4).is_ok());
        assert!(samples(8).is_ok());
        assert!(matches!(samples(3), Err(Error::InvalidArgument(_))));
        assert!(matches!(samples(16), Err(Error::InvalidArgument(_))));
        assert!(matches!(samples(0), Err(Error::InvalidArgument(_))));
    }

    #[test]
    fn compressed_formats_reject_memoryless_and_multisampling() {
        assert!(matches!(
            TextureDescriptor::new(16, 16, PixelFormat::Bc1Rgba)
                .with_storage_mode(StorageMode::Memoryless)
                .with_usage(TextureUsage::RENDER_TARGET)
                .validate(),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            TextureDescriptor::new(16, 16, PixelFormat::Bc3Rgba)
                .with_storage_mode(StorageMode::Private)
                .with_usage(TextureUsage::RENDER_TARGET)
                .with_sample_count(4)
                .validate(),
            Err(Error::InvalidArgument(_))
        ));
        assert!(
            TextureDescriptor::new(16, 16, PixelFormat::Bc2Rgba)
                .with_storage_mode(StorageMode::Shared)
                .validate()
                .is_ok()
        );
    }

    #[test]
    fn row_layout_follows_the_pixel_format() {
        assert_eq!(PixelFormat::Bgra8Unorm.min_bytes_per_row(7), 28);
        assert_eq!(PixelFormat::Depth32Float.min_bytes_per_row(3), 12);
        assert_eq!(PixelFormat::B5G6R5Unorm.min_bytes_per_row(3), 6);
        assert_eq!(PixelFormat::R8Unorm.min_bytes_per_row(7), 7);
        // 5 pixels of BC1 is two 8-byte blocks.
        assert_eq!(PixelFormat::Bc1Rgba.min_bytes_per_row(5), 16);
        assert_eq!(PixelFormat::Bc1Rgba.min_bytes_per_row(4), 8);
        assert_eq!(PixelFormat::Bc3Rgba.bytes_per_block(), Some(16));
        assert_eq!(PixelFormat::Bgra8Unorm.bytes_per_block(), None);
        assert_eq!(PixelFormat::Bc1Rgba.bytes_per_pixel(), None);
        assert!(PixelFormat::Bc1Rgba.is_compressed());
        assert!(!PixelFormat::Rgba8Unorm.is_compressed());
    }

    #[test]
    fn mip_dimensions_halve_down_to_one() {
        let Some(device) = device() else {
            return;
        };
        let texture = Texture::new(
            &device,
            &TextureDescriptor::new(8, 4, PixelFormat::Bgra8Unorm).with_mip_levels(4),
        )
        .expect("8x4 with four levels");
        assert_eq!(texture.mip_dimensions(0), Some((8, 4)));
        assert_eq!(texture.mip_dimensions(1), Some((4, 2)));
        assert_eq!(texture.mip_dimensions(2), Some((2, 1)));
        assert_eq!(texture.mip_dimensions(3), Some((1, 1)));
        assert_eq!(texture.mip_dimensions(4), None);
    }

    #[test]
    fn shared_texture_round_trips_a_region() {
        let Some(device) = device() else {
            return;
        };
        let texture = Texture::new(
            &device,
            &TextureDescriptor::new(8, 8, PixelFormat::Rgba8Unorm),
        )
        .expect("shared RGBA8 texture");
        assert!(texture.is_cpu_visible());
        assert_eq!(texture.storage_mode(), StorageMode::Shared);

        let mut upload = vec![0u8; 4 * 16];
        for (index, byte) in upload.iter_mut().enumerate() {
            *byte = u8::try_from(index % 251 + 1).unwrap_or(0);
        }
        texture
            .replace_region(0, 2, 2, 4, 4, &upload, 16)
            .expect("a 4x4 corner of an 8x8 level fits");

        let mut readback = vec![0u8; 8 * 32];
        texture
            .get_bytes(0, 0, 0, 8, 8, &mut readback, 32)
            .expect("the whole base level");
        for row in 0..4usize {
            let source = &upload[row * 16..(row + 1) * 16];
            let start = (row + 2) * 32 + 2 * 4;
            assert_eq!(&readback[start..start + 16], source, "row {row}");
        }
        assert!(
            readback[0..32].iter().all(|byte| *byte == 0),
            "the untouched top row stays clear"
        );
    }

    #[test]
    fn compressed_region_must_start_on_a_block_boundary() {
        let Some(device) = device() else {
            return;
        };
        if !device.raw().supportsBCTextureCompression() {
            return;
        }
        let Ok(texture) =
            Texture::new(&device, &TextureDescriptor::new(8, 8, PixelFormat::Bc1Rgba))
        else {
            return;
        };
        // One 4x4 block of BC1 is 8 bytes, so a block row is 8 bytes.
        texture
            .replace_region(0, 0, 0, 4, 4, &[0x11; 8], 8)
            .expect("the top-left block is block-aligned");
        assert!(matches!(
            texture.replace_region(0, 2, 0, 4, 4, &[0x11; 8], 8),
            Err(Error::InvalidArgument(_))
        ));
        // A 2x2 region rounds up to one whole block.
        texture
            .replace_region(0, 4, 4, 2, 2, &[0x22; 8], 8)
            .expect("a partial block rounds up");

        let mut readback = [0u8; 8];
        texture
            .get_bytes(0, 0, 0, 4, 4, &mut readback, 8)
            .expect("one block row");
        assert_eq!(readback, [0x11; 8]);
        texture
            .get_bytes(0, 4, 4, 2, 2, &mut readback, 8)
            .expect("the rounded block");
        assert_eq!(readback, [0x22; 8]);
    }

    /// Four distinct blocks of `block_bytes` bytes, so an upload that reorders,
    /// truncates or pads them is visible in the comparison.
    fn blocks(block_bytes: usize) -> Vec<u8> {
        (0..4 * block_bytes)
            .map(|index| u8::try_from(index + 1).unwrap_or(0))
            .collect()
    }

    #[test]
    fn compressed_textures_round_trip_four_blocks() {
        let Some(device) = device() else {
            return;
        };
        if !device.supports_bc_texture_compression() {
            return;
        }
        // An 8x8 level is 2x2 blocks: 32 bytes of BC1 at 16 bytes per block
        // row, 64 bytes of BC3 at 32.
        for (format, bytes_per_row) in [(PixelFormat::Bc1Rgba, 16u32), (PixelFormat::Bc3Rgba, 32)] {
            let block_bytes = usize::try_from(format.bytes_per_block().expect("a BC format"))
                .expect("block size fits usize");
            let uploaded = blocks(block_bytes);
            let texture = Texture::new(&device, &TextureDescriptor::new(8, 8, format))
                .expect("a shared block-compressed texture");
            texture
                .replace_region(0, 0, 0, 8, 8, &uploaded, bytes_per_row)
                .expect("2x2 blocks fit an 8x8 level");

            let mut readback = vec![0u8; uploaded.len() + 16];
            texture
                .get_bytes(0, 0, 0, 8, 8, &mut readback, bytes_per_row)
                .expect("the whole base level");
            assert_eq!(
                &readback[..uploaded.len()],
                &uploaded[..],
                "{format:?} round-trips every block byte-exact"
            );
            assert!(
                readback[uploaded.len()..].iter().all(|byte| *byte == 0),
                "{format:?} wrote no further than the blocks it was given"
            );

            // A block-compressed region starts on a block boundary and covers
            // whole blocks, so an origin inside a block is an argument error and
            // a slice too short for its block rows is out of bounds.
            assert!(matches!(
                texture.replace_region(0, 2, 0, 4, 4, &uploaded, bytes_per_row),
                Err(Error::InvalidArgument(_))
            ));
            assert!(matches!(
                texture.replace_region(0, 0, 2, 4, 4, &uploaded, bytes_per_row),
                Err(Error::InvalidArgument(_))
            ));
            let short = &uploaded[..uploaded.len() - 1];
            assert!(matches!(
                texture.replace_region(0, 0, 0, 8, 8, short, bytes_per_row),
                Err(Error::OutOfBounds { .. })
            ));
            assert!(matches!(
                texture.get_bytes(
                    0,
                    0,
                    0,
                    8,
                    8,
                    &mut readback[..uploaded.len() - 1],
                    bytes_per_row
                ),
                Err(Error::OutOfBounds { .. })
            ));
        }
    }

    #[test]
    fn region_bounds_and_slice_length_are_checked() {
        let Some(device) = device() else {
            return;
        };
        let texture = Texture::new(
            &device,
            &TextureDescriptor::new(4, 4, PixelFormat::Bgra8Unorm),
        )
        .expect("4x4 BGRA8 texture");
        assert!(matches!(
            texture.replace_region(0, 2, 0, 4, 4, &[0; 64], 16),
            Err(Error::OutOfBounds { .. })
        ));
        assert!(matches!(
            texture.replace_region(0, 0, 2, 4, 4, &[0; 64], 16),
            Err(Error::OutOfBounds { .. })
        ));
        assert!(matches!(
            texture.replace_region(0, 0, 0, 4, 4, &[0; 32], 16),
            Err(Error::OutOfBounds { .. })
        ));
        assert!(matches!(
            texture.replace_region(1, 0, 0, 4, 4, &[0; 64], 16),
            Err(Error::OutOfBounds { .. })
        ));
        assert!(matches!(
            texture.get_bytes(0, 0, 0, 4, 4, &mut [0; 32], 16),
            Err(Error::OutOfBounds { .. })
        ));
        // A stride below the format minimum is an argument error, not a copy.
        assert!(matches!(
            texture.replace_region(0, 0, 0, 4, 4, &[0; 64], 8),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            texture.get_bytes(0, 0, 0, 0, 4, &mut [0; 64], 16),
            Err(Error::InvalidArgument(_))
        ));
    }

    #[test]
    fn texture_view_shares_the_source_storage() {
        let Some(device) = device() else {
            return;
        };
        let plain = Texture::new(
            &device,
            &TextureDescriptor::new(4, 4, PixelFormat::Bgra8Unorm),
        )
        .expect("shared BGRA8 texture");
        assert!(matches!(
            plain.new_texture_view(PixelFormat::Rgba8Unorm),
            Err(Error::InvalidArgument(_))
        ));

        let viewable = Texture::new(
            &device,
            &TextureDescriptor::new(4, 4, PixelFormat::Bgra8Unorm)
                .with_usage(TextureUsage::SHADER_READ | TextureUsage::PIXEL_FORMAT_VIEW),
        )
        .expect("a texture views are allowed from");
        let view = viewable
            .new_texture_view(PixelFormat::Rgba8Unorm)
            .expect("an RGBA8 view of a BGRA8 texture");
        assert_eq!(view.pixel_format(), PixelFormat::Rgba8Unorm);
        assert_eq!((view.width(), view.height()), (4, 4));
        assert_eq!(view.storage_mode(), StorageMode::Shared);

        // One allocation: the bytes uploaded through the source are what the
        // view reads back.
        viewable
            .replace_region(0, 0, 0, 1, 1, &[1, 2, 3, 4], 4)
            .expect("upload through the source");
        let mut back = [0u8; 4];
        view.get_bytes(0, 0, 0, 1, 1, &mut back, 4)
            .expect("read through the view");
        assert_eq!(back, [1, 2, 3, 4], "the view does not share the storage");
    }

    #[test]
    fn private_textures_refuse_cpu_access() {
        let Some(device) = device() else {
            return;
        };
        let texture = Texture::new(
            &device,
            &TextureDescriptor::new(4, 4, PixelFormat::Bgra8Unorm)
                .with_storage_mode(StorageMode::Private),
        )
        .expect("private BGRA8 texture");
        assert!(!texture.is_cpu_visible());
        assert!(matches!(
            texture.replace_region(0, 0, 0, 4, 4, &[0; 64], 16),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            texture.get_bytes(0, 0, 0, 4, 4, &mut [0; 64], 16),
            Err(Error::InvalidArgument(_))
        ));
    }

    #[test]
    fn the_d3d_formats_report_their_pixel_or_block_size() {
        for (format, bytes) in [
            (PixelFormat::Bgra8Unorm, 4),
            (PixelFormat::Rgba8UnormSrgb, 4),
            (PixelFormat::Bgra8UnormSrgb, 4),
            (PixelFormat::R16Float, 2),
            (PixelFormat::Rg16Float, 4),
            (PixelFormat::Rgba16Float, 8),
            (PixelFormat::R32Float, 4),
            (PixelFormat::Rg32Float, 8),
            (PixelFormat::Rgba32Float, 16),
            (PixelFormat::R8Uint, 1),
            (PixelFormat::R8Sint, 1),
            (PixelFormat::R16Uint, 2),
            (PixelFormat::R16Sint, 2),
            (PixelFormat::R32Uint, 4),
            (PixelFormat::R32Sint, 4),
            (PixelFormat::Rg32Uint, 8),
            (PixelFormat::Rg32Sint, 8),
            (PixelFormat::Rgba32Uint, 16),
            (PixelFormat::Rgba32Sint, 16),
            (PixelFormat::Rgb10a2Unorm, 4),
            (PixelFormat::Rg11b10Float, 4),
            (PixelFormat::Depth16Unorm, 2),
            (PixelFormat::Stencil8, 1),
            (PixelFormat::Bc4RUnorm, 8),
            (PixelFormat::Bc5RgUnorm, 16),
            (PixelFormat::Bc6HFloat, 16),
            (PixelFormat::Bc7RgbaUnorm, 16),
            (PixelFormat::Bc7RgbaUnormSrgb, 16),
        ] {
            assert_eq!(
                format.bytes_per_pixel_or_block(),
                bytes,
                "{format:?} reports the wrong pixel or block size"
            );
        }
    }

    #[test]
    fn block_compressed_formats_are_flagged_and_sized_in_blocks() {
        for format in [
            PixelFormat::Bc1Rgba,
            PixelFormat::Bc2Rgba,
            PixelFormat::Bc3Rgba,
            PixelFormat::Bc4RUnorm,
            PixelFormat::Bc5RgUnorm,
            PixelFormat::Bc6HFloat,
            PixelFormat::Bc7RgbaUnorm,
            PixelFormat::Bc7RgbaUnormSrgb,
        ] {
            assert!(
                format.is_compressed(),
                "{format:?} is not marked compressed"
            );
            assert!(
                format.bytes_per_pixel().is_none(),
                "{format:?} claims a per-pixel size"
            );
            assert_eq!(
                format.block_dimensions(),
                Some((4, 4)),
                "{format:?} is not a 4x4 block format"
            );
        }
        assert!(!PixelFormat::Rgba8Unorm.is_compressed());
        assert!(!PixelFormat::Depth16Unorm.is_compressed());
    }

    #[test]
    fn depth_and_stencil_formats_are_told_apart() {
        assert!(PixelFormat::Depth16Unorm.is_depth());
        assert!(!PixelFormat::Depth16Unorm.has_stencil());
        assert!(PixelFormat::Depth32Float.is_depth());
        assert!(PixelFormat::Depth32FloatStencil8.has_stencil());
        assert!(PixelFormat::Stencil8.has_stencil());
        assert!(!PixelFormat::Stencil8.is_depth());
        assert!(PixelFormat::Stencil8.is_stencil_only());
        assert!(!PixelFormat::Depth32Float.is_stencil_only());
        assert!(!PixelFormat::Bgra8Unorm.is_depth());
        assert!(!PixelFormat::Bgra8Unorm.has_stencil());
    }

    #[test]
    fn a_texture_type_is_derived_from_the_sample_count() {
        let single = TextureDescriptor::new(4, 4, PixelFormat::Bgra8Unorm);
        assert_eq!(single.texture_type(), TextureType::D2);
        let multisampled = TextureDescriptor::new(4, 4, PixelFormat::Bgra8Unorm)
            .with_storage_mode(StorageMode::Private)
            .with_usage(TextureUsage::RENDER_TARGET)
            .with_sample_count(4);
        assert_eq!(multisampled.texture_type(), TextureType::D2Multisample);
        assert!(
            multisampled
                .with_texture_type(TextureType::D2)
                .validate()
                .is_err(),
            "an explicit D2 with four samples must be rejected"
        );
    }

    #[test]
    fn cube_and_three_dimensional_shapes_are_checked() {
        let cube = |width: u32, height: u32, faces: u32| {
            TextureDescriptor::new(width, height, PixelFormat::Bgra8Unorm)
                .with_texture_type(TextureType::Cube)
                .with_array_length(faces)
                .validate()
        };
        assert!(cube(8, 8, 6).is_ok());
        assert!(
            cube(8, 8, 12).is_ok(),
            "a cube array is a whole number of cubes"
        );
        assert!(matches!(cube(8, 4, 6), Err(Error::InvalidArgument(_))));
        assert!(matches!(cube(8, 8, 5), Err(Error::InvalidArgument(_))));

        let volume = |depth: u32| {
            TextureDescriptor::new(8, 8, PixelFormat::Bgra8Unorm)
                .with_texture_type(TextureType::D3)
                .with_depth(depth)
                .validate()
        };
        assert!(volume(1).is_ok());
        assert!(volume(64).is_ok());
        assert!(matches!(volume(0), Err(Error::Unsupported(_))));
        assert!(matches!(
            volume(MAX_TEXTURE_DIMENSION_3D + 1),
            Err(Error::Unsupported(_))
        ));

        assert!(matches!(
            TextureDescriptor::new(8, 8, PixelFormat::Bgra8Unorm)
                .with_depth(4)
                .validate(),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            TextureDescriptor::new(8, 4, PixelFormat::Bgra8Unorm)
                .with_texture_type(TextureType::D1)
                .validate(),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            TextureDescriptor::new(8, 1, PixelFormat::Bgra8Unorm)
                .with_texture_type(TextureType::D2)
                .with_array_length(4)
                .validate(),
            Err(Error::InvalidArgument(_))
        ));
    }

    #[test]
    fn an_array_and_volume_texture_report_their_shape() {
        let Some(device) = device() else {
            return;
        };
        let array = Texture::new(
            &device,
            &TextureDescriptor::new(4, 4, PixelFormat::Bgra8Unorm)
                .with_texture_type(TextureType::D2Array)
                .with_array_length(3),
        )
        .expect("a 2D array texture");
        assert_eq!(array.texture_type(), TextureType::D2Array);
        assert_eq!(array.array_length(), 3);
        assert_eq!(array.depth(), 1);

        // A 3D texture may exceed one depth, which only the depth field records.
        let volume = Texture::new(
            &device,
            &TextureDescriptor::new(4, 4, PixelFormat::Bgra8Unorm)
                .with_texture_type(TextureType::D3)
                .with_depth(4),
        )
        .expect("a 3D texture");
        assert_eq!(volume.texture_type(), TextureType::D3);
        assert_eq!(volume.depth(), 4);
        assert_eq!(volume.array_length(), 1);
    }

    #[test]
    fn a_ranged_view_addresses_one_slice_and_its_levels() {
        let Some(device) = device() else {
            return;
        };
        let source = Texture::new(
            &device,
            &TextureDescriptor::new(8, 8, PixelFormat::Bgra8Unorm)
                .with_texture_type(TextureType::D2Array)
                .with_array_length(2)
                .with_mip_levels(3)
                .with_usage(TextureUsage::SHADER_READ | TextureUsage::PIXEL_FORMAT_VIEW),
        )
        .expect("a viewable array texture");

        let view = source
            .new_texture_view_range(PixelFormat::Rgba8Unorm, TextureType::D2Array, 0..3, 1..2)
            .expect("a one-slice view over every level");
        assert_eq!(view.array_length(), 1);
        assert_eq!(view.mip_levels(), 3);
        assert_eq!(view.pixel_format(), PixelFormat::Rgba8Unorm);
        assert_eq!((view.width(), view.height()), (8, 8));

        // A view starting at level 1 has that level's dimensions as its own
        // level 0, and one level of storage.
        let tail = source
            .new_texture_view_range(PixelFormat::Rgba8Unorm, TextureType::D2Array, 1..3, 0..1)
            .expect("a view over the mip tail");
        assert_eq!(tail.mip_levels(), 2);
        assert_eq!((tail.width(), tail.height()), (4, 4));

        for (mips, slices) in [
            (0..4_u32, 0..1_u32), // past the last level
            (2..2, 0..1),         // empty range
            (0..1, 0..3),         // past the last slice
            (0..1, 1..1),         // empty slice range
        ] {
            let viewed = source.new_texture_view_range(
                PixelFormat::Rgba8Unorm,
                TextureType::D2Array,
                mips.clone(),
                slices.clone(),
            );
            assert!(
                matches!(viewed, Err(Error::InvalidArgument(_))),
                "{mips:?} / {slices:?} should have been rejected"
            );
        }
        assert!(
            matches!(
                source.new_texture_view_range(
                    PixelFormat::Rgba8Unorm,
                    TextureType::Cube,
                    0..1,
                    0..2
                ),
                Err(Error::InvalidArgument(_))
            ),
            "two slices are not a whole cube"
        );
    }

    #[test]
    fn a_view_needs_pixel_format_view_usage() {
        let Some(device) = device() else {
            return;
        };
        let source = Texture::new(
            &device,
            &TextureDescriptor::new(4, 4, PixelFormat::Bgra8Unorm)
                .with_usage(TextureUsage::SHADER_READ),
        )
        .expect("a non-viewable texture");
        assert!(matches!(
            source.new_texture_view_range(PixelFormat::Rgba8Unorm, TextureType::D2, 0..1, 0..1),
            Err(Error::InvalidArgument(_))
        ));
    }
}
