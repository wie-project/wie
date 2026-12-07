//! Textures and pixel formats.

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::{MTLPixelFormat, MTLTexture};

/// The pixel formats this crate supports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PixelFormat {
    Bgra8Unorm,
    Rgba8Unorm,
    R8Unorm,
    B5G6R5Unorm,
    Depth32Float,
    Depth32FloatStencil8,
    Bc1Rgba,
    Bc2Rgba,
    Bc3Rgba,
}

impl PixelFormat {
    /// The matching Metal format.
    pub(crate) fn to_mtl(self) -> MTLPixelFormat {
        match self {
            Self::Bgra8Unorm => MTLPixelFormat::BGRA8Unorm,
            Self::Rgba8Unorm => MTLPixelFormat::RGBA8Unorm,
            Self::R8Unorm => MTLPixelFormat::R8Unorm,
            Self::B5G6R5Unorm => MTLPixelFormat::B5G6R5Unorm,
            Self::Depth32Float => MTLPixelFormat::Depth32Float,
            Self::Depth32FloatStencil8 => MTLPixelFormat::Depth32Float_Stencil8,
            Self::Bc1Rgba => MTLPixelFormat::BC1_RGBA,
            Self::Bc2Rgba => MTLPixelFormat::BC2_RGBA,
            Self::Bc3Rgba => MTLPixelFormat::BC3_RGBA,
        }
    }

    /// Whether this is a depth (or depth+stencil) format.
    pub fn is_depth(self) -> bool {
        matches!(self, Self::Depth32Float | Self::Depth32FloatStencil8)
    }

    /// Whether this format has a stencil aspect.
    pub fn has_stencil(self) -> bool {
        matches!(self, Self::Depth32FloatStencil8)
    }
}

/// A GPU texture. Size and format are cached so bounds checks need no Metal
/// call.
pub struct Texture {
    pub(crate) raw: Retained<ProtocolObject<dyn MTLTexture>>,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) format: PixelFormat,
    pub(crate) mip_levels: u32,
}

impl Texture {
    /// The underlying Metal object, for sibling modules.
    pub(crate) fn raw(&self) -> &ProtocolObject<dyn MTLTexture> {
        &self.raw
    }

    /// Width in pixels of mip level 0.
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Height in pixels of mip level 0.
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Pixel format.
    pub fn pixel_format(&self) -> PixelFormat {
        self.format
    }

    /// Number of mip levels.
    pub fn mip_levels(&self) -> u32 {
        self.mip_levels
    }
}
