//! `VkFormat` and the Metal format that holds the same bits.

use safe_metal::texture::{PixelFormat, Swizzle};

pub(crate) const B8G8R8A8_UNORM: u32 = 44;
pub(crate) const B8G8R8A8_SRGB: u32 = 50;

/// Red and blue exchanged: Metal has the packed 16-bit formats in one channel
/// order only.
const BGRA: [Swizzle; 4] = [Swizzle::Blue, Swizzle::Green, Swizzle::Red, Swizzle::Alpha];

/// How one `VkFormat` is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Format {
    pub(crate) pixel: PixelFormat,
    /// What each channel of a view reads before the guest's own mapping.
    pub(crate) swizzle: [Swizzle; 4],
}

/// The Metal format of a `VkFormat`, `None` when there is none.
///
/// The 24-bit depth formats are absent because Apple GPUs have none; Vulkan lets
/// a device leave them out as long as it has a 32-bit one.
pub(crate) fn lookup(format: u32) -> Option<Format> {
    let swapped = |pixel| {
        Some(Format {
            pixel,
            swizzle: BGRA,
        })
    };
    let pixel = match format {
        2 => PixelFormat::Abgr4Unorm,
        3 => return swapped(PixelFormat::Abgr4Unorm),
        4 => PixelFormat::B5G6R5Unorm,
        5 => return swapped(PixelFormat::B5G6R5Unorm),
        6 => PixelFormat::A1bgr5Unorm,
        7 => return swapped(PixelFormat::A1bgr5Unorm),
        8 => PixelFormat::Bgr5a1Unorm,
        9 => PixelFormat::R8Unorm,
        10 => PixelFormat::R8Snorm,
        13 => PixelFormat::R8Uint,
        14 => PixelFormat::R8Sint,
        16 => PixelFormat::Rg8Unorm,
        17 => PixelFormat::Rg8Snorm,
        20 => PixelFormat::Rg8Uint,
        21 => PixelFormat::Rg8Sint,
        // The `A8B8G8R8_*_PACK32` formats are the same bytes as `R8G8B8A8_*`.
        37 | 51 => PixelFormat::Rgba8Unorm,
        38 | 52 => PixelFormat::Rgba8Snorm,
        41 | 55 => PixelFormat::Rgba8Uint,
        42 | 56 => PixelFormat::Rgba8Sint,
        43 | 57 => PixelFormat::Rgba8UnormSrgb,
        B8G8R8A8_UNORM => PixelFormat::Bgra8Unorm,
        B8G8R8A8_SRGB => PixelFormat::Bgra8UnormSrgb,
        64 => PixelFormat::Rgb10a2Unorm,
        68 => PixelFormat::Rgb10a2Uint,
        70 => PixelFormat::R16Unorm,
        71 => PixelFormat::R16Snorm,
        74 => PixelFormat::R16Uint,
        75 => PixelFormat::R16Sint,
        76 => PixelFormat::R16Float,
        77 => PixelFormat::Rg16Unorm,
        78 => PixelFormat::Rg16Snorm,
        81 => PixelFormat::Rg16Uint,
        82 => PixelFormat::Rg16Sint,
        83 => PixelFormat::Rg16Float,
        91 => PixelFormat::Rgba16Unorm,
        92 => PixelFormat::Rgba16Snorm,
        95 => PixelFormat::Rgba16Uint,
        96 => PixelFormat::Rgba16Sint,
        97 => PixelFormat::Rgba16Float,
        98 => PixelFormat::R32Uint,
        99 => PixelFormat::R32Sint,
        100 => PixelFormat::R32Float,
        101 => PixelFormat::Rg32Uint,
        102 => PixelFormat::Rg32Sint,
        103 => PixelFormat::Rg32Float,
        107 => PixelFormat::Rgba32Uint,
        108 => PixelFormat::Rgba32Sint,
        109 => PixelFormat::Rgba32Float,
        122 => PixelFormat::Rg11b10Float,
        123 => PixelFormat::Rgb9e5Float,
        124 => PixelFormat::Depth16Unorm,
        126 => PixelFormat::Depth32Float,
        127 => PixelFormat::Stencil8,
        130 => PixelFormat::Depth32FloatStencil8,
        131 | 133 => PixelFormat::Bc1Rgba,
        132 | 134 => PixelFormat::Bc1RgbaSrgb,
        135 => PixelFormat::Bc2Rgba,
        136 => PixelFormat::Bc2RgbaSrgb,
        137 => PixelFormat::Bc3Rgba,
        138 => PixelFormat::Bc3RgbaSrgb,
        139 => PixelFormat::Bc4RUnorm,
        140 => PixelFormat::Bc4RSnorm,
        141 => PixelFormat::Bc5RgUnorm,
        142 => PixelFormat::Bc5RgSnorm,
        143 => PixelFormat::Bc6HUfloat,
        144 => PixelFormat::Bc6HFloat,
        145 => PixelFormat::Bc7RgbaUnorm,
        146 => PixelFormat::Bc7RgbaUnormSrgb,
        _ => return None,
    };
    Some(Format {
        pixel,
        swizzle: Swizzle::IDENTITY,
    })
}

/// How a shader reads the texels of a format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Numeric {
    Float,
    Unsigned,
    Signed,
}

pub(crate) fn numeric(pixel: PixelFormat) -> Numeric {
    match pixel {
        PixelFormat::R8Uint
        | PixelFormat::Rg8Uint
        | PixelFormat::Rgba8Uint
        | PixelFormat::Rgb10a2Uint
        | PixelFormat::R16Uint
        | PixelFormat::Rg16Uint
        | PixelFormat::Rgba16Uint
        | PixelFormat::R32Uint
        | PixelFormat::Rg32Uint
        | PixelFormat::Rgba32Uint
        | PixelFormat::Stencil8
        | PixelFormat::X32Stencil8 => Numeric::Unsigned,
        PixelFormat::R8Sint
        | PixelFormat::Rg8Sint
        | PixelFormat::Rgba8Sint
        | PixelFormat::R16Sint
        | PixelFormat::Rg16Sint
        | PixelFormat::Rgba16Sint
        | PixelFormat::R32Sint
        | PixelFormat::Rg32Sint
        | PixelFormat::Rgba32Sint => Numeric::Signed,
        _ => Numeric::Float,
    }
}

/// Whether a format holds depth, stencil or both.
pub(crate) fn is_depth_stencil(pixel: PixelFormat) -> bool {
    pixel.is_depth() || pixel.has_stencil()
}

/// The `VkFormatFeatureFlags` of a format, for images and for buffers.
pub(crate) fn features(format: u32) -> (u32, u32) {
    const SAMPLED_IMAGE: u32 = 0x1;
    const STORAGE_IMAGE: u32 = 0x2;
    const STORAGE_IMAGE_ATOMIC: u32 = 0x4;
    const VERTEX_BUFFER: u32 = 0x40;
    const COLOR_ATTACHMENT: u32 = 0x80;
    const COLOR_ATTACHMENT_BLEND: u32 = 0x100;
    const DEPTH_STENCIL_ATTACHMENT: u32 = 0x200;
    const BLIT_SRC: u32 = 0x400;
    const BLIT_DST: u32 = 0x800;
    const FILTER_LINEAR: u32 = 0x1000;
    const TRANSFER: u32 = 0x4000 | 0x8000;

    let vertex = if super::graphics::vertex_format(format).is_some() {
        VERTEX_BUFFER
    } else {
        0
    };
    let Some(entry) = lookup(format) else {
        return (0, vertex);
    };
    let any = SAMPLED_IMAGE | BLIT_SRC | TRANSFER;
    let pixel = entry.pixel;
    let images = if is_depth_stencil(pixel) {
        any | DEPTH_STENCIL_ATTACHMENT | if pixel.is_depth() { BLIT_DST } else { 0 }
    } else if pixel.is_compressed() || pixel == PixelFormat::Rgb9e5Float {
        any | FILTER_LINEAR
    } else {
        let packed = matches!(
            pixel,
            PixelFormat::Abgr4Unorm
                | PixelFormat::A1bgr5Unorm
                | PixelFormat::Bgr5a1Unorm
                | PixelFormat::B5G6R5Unorm
        );
        let srgb = matches!(
            pixel,
            PixelFormat::Rgba8UnormSrgb | PixelFormat::Bgra8UnormSrgb
        );
        let filtered = match pixel {
            PixelFormat::R32Float | PixelFormat::Rg32Float | PixelFormat::Rgba32Float => 0,
            _ if numeric(pixel) == Numeric::Float => FILTER_LINEAR | COLOR_ATTACHMENT_BLEND,
            _ => 0,
        };
        let written = if packed || srgb { 0 } else { STORAGE_IMAGE };
        let atomic = match pixel {
            PixelFormat::R32Uint | PixelFormat::R32Sint => STORAGE_IMAGE_ATOMIC,
            _ => 0,
        };
        // A render target has no swizzle, so a format that needs one is only
        // read.
        let drawn = if entry.swizzle == Swizzle::IDENTITY {
            COLOR_ATTACHMENT | BLIT_DST | filtered
        } else {
            filtered & !COLOR_ATTACHMENT_BLEND
        };
        any | drawn | written | atomic
    };
    (images, vertex)
}

#[cfg(test)]
mod tests {
    use super::{features, lookup};

    /// Only what the backend can hold is offered: a guest picks its texture and
    /// depth formats from these bits.
    #[test]
    fn features_say_what_a_format_can_do() {
        assert_eq!(lookup(129), None, "D24_UNORM_S8_UINT has no Apple format");
        assert_eq!(features(129).0, 0);
        let rgba8 = features(37);
        assert_ne!(rgba8.0 & 0x80, 0, "RGBA8 is drawn into");
        assert_ne!(rgba8.1 & 0x40, 0, "and read by the vertex stage");
        let depth = features(130).0;
        assert_ne!(depth & 0x200, 0);
        assert_eq!(depth & 0x80, 0, "a depth format is not a colour attachment");
        // B5G6R5 needs its channels exchanged, which a render target cannot do.
        assert_eq!(features(5).0 & 0x80, 0);
        assert_ne!(features(5).0 & 0x1, 0);
    }
}
