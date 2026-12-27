//! `VkImage`, `VkImageView` and `VkSampler`.
//!
//! An image is one Metal texture with all its levels and layers. A view is a
//! Metal view of it, made when the guest makes the `VkImageView`, so a draw only
//! binds.

use std::sync::Arc;

use anyhow::Result;
use safe_metal::sampler::{
    AddressMode, BorderColor, CompareFunction, Filter, MipFilter, SamplerDescriptor, SamplerState,
};
use safe_metal::texture::{
    PixelFormat, StorageMode, Swizzle, Texture, TextureDescriptor, TextureType, TextureUsage,
};

use super::format::{self, Format};
use super::memory::write_requirements;
use super::{
    Fields, HandlerContext, VK_ERROR_FORMAT_NOT_SUPPORTED, VK_ERROR_INITIALIZATION_FAILED,
    VK_ERROR_OUT_OF_DEVICE_MEMORY, WinApiHandlerResult, arg, finish_result, finish_success,
    finish_with_id, offset_of, u64_at, write_u64,
};

/// `VK_IMAGE_ASPECT_STENCIL_BIT`.
pub(crate) const ASPECT_STENCIL: u32 = 0x4;
/// `VK_IMAGE_ASPECT_DEPTH_BIT`.
pub(crate) const ASPECT_DEPTH: u32 = 0x2;
/// `VK_REMAINING_MIP_LEVELS` and `VK_REMAINING_ARRAY_LAYERS`.
const REMAINING: u32 = u32::MAX;

/// What an image's offset in its memory is a multiple of.
const IMAGE_ALIGNMENT: u64 = 256;

/// One `VkImage`.
#[derive(Debug)]
pub(crate) struct ImageObject {
    pub(crate) format: Format,
    pub(crate) texture: Arc<Texture>,
}

impl ImageObject {
    /// A 2D view of one layer of one level, for a pass or a blit.
    pub(crate) fn single(&self, mip: u32, layer: u32) -> safe_metal::Result<Texture> {
        self.texture.new_texture_view_range(
            self.texture.pixel_format(),
            if self.texture.sample_count() > 1 {
                TextureType::D2Multisample
            } else {
                TextureType::D2
            },
            mip..mip.saturating_add(1),
            layer..layer.saturating_add(1),
        )
    }

    /// The width, height and depth of a level.
    pub(crate) fn extent(&self, mip: u32) -> [u32; 3] {
        let level = |size: u32| size.checked_shr(mip).unwrap_or(0).max(1);
        [
            level(self.texture.width()),
            level(self.texture.height()),
            level(self.texture.depth()),
        ]
    }

    /// A subresource count, with `VK_REMAINING_*` resolved.
    pub(crate) fn levels(&self, base: u32, count: u32) -> u32 {
        remaining(self.texture.mip_levels(), base, count)
    }

    pub(crate) fn layers(&self, base: u32, count: u32) -> u32 {
        remaining(self.texture.array_length(), base, count)
    }
}

fn remaining(total: u32, base: u32, count: u32) -> u32 {
    let left = total.saturating_sub(base);
    if count == REMAINING {
        left
    } else {
        count.min(left)
    }
}

/// One `VkImageView`.
#[derive(Debug)]
pub(crate) struct ImageView {
    /// Shared with the image when the view is all of it.
    pub(crate) texture: Arc<Texture>,
    /// The first layer and level of the image, as one 2D attachment. Only for a
    /// view a pass can draw into and whose `texture` is not already that.
    pub(crate) attachment: Option<Arc<Texture>>,
}

impl ImageView {
    pub(crate) fn attachment(&self) -> &Texture {
        self.attachment.as_ref().unwrap_or(&self.texture)
    }
}

/// Create the texture of an image.
pub(crate) fn create_texture(
    entry: Format,
    shape: &TextureDescriptor,
    usage: u32,
    mutable: bool,
) -> safe_metal::Result<Texture> {
    const STORAGE: u32 = 0x8;
    let gpu = crate::gpu::shared_gpu().ok_or(safe_metal::Error::Creation("GPU device"))?;
    let pixel = entry.pixel;
    let mut wanted = TextureUsage::SHADER_READ;
    if format::is_depth_stencil(pixel)
        || !(pixel.is_compressed() || pixel == PixelFormat::Rgb9e5Float)
    {
        // Clears and scaled copies are drawn, whatever the guest declared.
        wanted.insert(TextureUsage::RENDER_TARGET);
    }
    if usage & STORAGE != 0 {
        wanted.insert(TextureUsage::SHADER_WRITE);
        if matches!(pixel, PixelFormat::R32Uint | PixelFormat::R32Sint) {
            wanted.insert(TextureUsage::SHADER_ATOMIC);
        }
    }
    if mutable || (pixel.is_depth() && pixel.has_stencil()) {
        wanted.insert(TextureUsage::PIXEL_FORMAT_VIEW);
    }
    let shape = shape
        .with_storage_mode(StorageMode::Private)
        .with_usage(wanted);
    Texture::new(gpu.device(), &shape)
}

/// Handles `vulkan-1.dll!vkCreateImage`.
pub(crate) fn handle_vk_create_image(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const MUTABLE_FORMAT: u32 = 0x8;
    let (info, out) = (arg(ctx.engine, 1)?, arg(ctx.engine, 3)?);
    let info = Fields::<88>::read(ctx.engine, info)?;
    let (flags, dimensions, vk_format) = (info.u32(16), info.u32(20), info.u32(24));
    let [width, height, depth] = [info.u32(28), info.u32(32), info.u32(36)];
    let (mips, layers, samples) = (info.u32(40), info.u32(44), info.u32(48));
    let Some(entry) = format::lookup(vk_format) else {
        return finish_result(ctx, VK_ERROR_FORMAT_NOT_SUPPORTED);
    };
    let shape = TextureDescriptor::new(width, height, entry.pixel).with_mip_levels(mips);
    let shape = match (dimensions, layers) {
        (2, _) => shape
            .with_texture_type(TextureType::D3)
            .with_depth(depth.max(1)),
        _ if samples > 1 => shape
            .with_texture_type(TextureType::D2Multisample)
            .with_sample_count(samples),
        // A cube is a view of an array. A 1D image is one row of a 2D one.
        (_, 0 | 1) => shape,
        (_, layers) => shape
            .with_texture_type(TextureType::D2Array)
            .with_array_length(layers),
    };
    match create_texture(entry, &shape, info.u32(56), flags & MUTABLE_FORMAT != 0) {
        Ok(texture) => {
            let state = ctx.state.vulkan();
            let id = state.next_id();
            state.images.insert(
                id,
                ImageObject {
                    format: entry,
                    texture: Arc::new(texture),
                },
            );
            finish_with_id(ctx, out, id)
        }
        Err(error) => {
            tracing::warn!(target: "wiegui", %error, vk_format, width, height, "vkCreateImage");
            finish_result(ctx, VK_ERROR_OUT_OF_DEVICE_MEMORY)
        }
    }
}

/// How many bytes a guest should set aside for an image.
fn image_size(image: &ImageObject) -> u64 {
    let pixel = image.texture.pixel_format();
    let stencil = u64::from(pixel.is_depth() && pixel.has_stencil());
    let mut total = 0_u64;
    for mip in 0..image.texture.mip_levels() {
        let [width, height, depth] = image.extent(mip);
        let row = u64::from(pixel.min_bytes_per_row(width));
        let rows = u64::from(pixel.row_count(height));
        let texels = u64::from(width).saturating_mul(u64::from(height));
        let level = row
            .saturating_mul(rows)
            .saturating_add(texels.saturating_mul(stencil));
        total = total.saturating_add(level.saturating_mul(u64::from(depth)));
    }
    total
        .saturating_mul(u64::from(image.texture.array_length()))
        .saturating_mul(u64::from(image.texture.sample_count().max(1)))
}

fn image_requirements(
    ctx: &mut HandlerContext<'_>,
    image: u64,
    out: u64,
) -> Result<WinApiHandlerResult> {
    let size = ctx
        .state
        .vulkan()
        .images
        .get(&image)
        .map_or(IMAGE_ALIGNMENT, image_size);
    write_requirements(ctx, out, size, IMAGE_ALIGNMENT)?;
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkGetImageMemoryRequirements`.
pub(crate) fn handle_vk_get_image_memory_requirements(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (image, out) = (arg(ctx.engine, 1)?, arg(ctx.engine, 2)?);
    image_requirements(ctx, image, out)
}

/// Handles `vulkan-1.dll!vkGetImageMemoryRequirements2`.
pub(crate) fn handle_vk_get_image_memory_requirements2(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (info, out) = (arg(ctx.engine, 1)?, arg(ctx.engine, 2)?);
    let image = u64_at(ctx.engine, info, 16)?;
    image_requirements(ctx, image, offset_of(out, 16))
}

/// Handles `vulkan-1.dll!vkGetImageSubresourceLayout`. Linear images are not
/// offered (no format has linear features), so there is no layout to tell.
pub(crate) fn handle_vk_get_image_subresource_layout(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let out = arg(ctx.engine, 3)?;
    for field in 0..5 {
        write_u64(ctx.engine, offset_of(out, field * 8), 0)?;
    }
    finish_success(ctx)
}

/// Handles `vulkan-1.dll!vkCreateImageView`.
pub(crate) fn handle_vk_create_image_view(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (info, out) = (arg(ctx.engine, 1)?, arg(ctx.engine, 3)?);
    let info = Fields::<80>::read(ctx.engine, info)?;
    let (image, vk_format) = (info.u64(24), info.u32(36));
    let state = ctx.state.vulkan();
    let (Some(record), Some(entry)) = (state.images.get(&image), format::lookup(vk_format)) else {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    };
    let mapping = [info.u32(40), info.u32(44), info.u32(48), info.u32(52)];
    match create_view(
        record,
        entry,
        info.u32(32),
        mapping,
        &SubresourceRange {
            aspects: info.u32(56),
            mip: info.u32(60),
            mips: info.u32(64),
            layer: info.u32(68),
            layers: info.u32(72),
        },
    ) {
        Ok(view) => {
            let id = state.next_id();
            state.image_views.insert(id, view);
            finish_with_id(ctx, out, id)
        }
        Err(error) => {
            tracing::warn!(target: "wiegui", %error, vk_format, "vkCreateImageView");
            finish_result(ctx, VK_ERROR_OUT_OF_DEVICE_MEMORY)
        }
    }
}

/// `VkImageSubresourceRange`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SubresourceRange {
    pub(crate) aspects: u32,
    pub(crate) mip: u32,
    pub(crate) mips: u32,
    pub(crate) layer: u32,
    pub(crate) layers: u32,
}

fn create_view(
    image: &ImageObject,
    entry: Format,
    view_type: u32,
    mapping: [u32; 4],
    range: &SubresourceRange,
) -> safe_metal::Result<ImageView> {
    let source = &image.texture;
    let kind = match view_type {
        2 => TextureType::D3,
        3 => TextureType::Cube,
        6 => TextureType::CubeArray,
        1 | 0 if source.sample_count() > 1 => TextureType::D2Multisample,
        4 | 5 => TextureType::D2Array,
        _ => TextureType::D2,
    };
    // Sampling the stencil of a combined texture needs a view of that plane.
    let stencil = range.aspects & (ASPECT_DEPTH | ASPECT_STENCIL) == ASPECT_STENCIL;
    let pixel = if stencil && entry.pixel == PixelFormat::Depth32FloatStencil8 {
        PixelFormat::X32Stencil8
    } else {
        entry.pixel
    };
    let swizzle = component_mapping(mapping, entry.swizzle);
    let mips = range.mip
        ..range
            .mip
            .saturating_add(image.levels(range.mip, range.mips));
    let layers = range.layer
        ..range
            .layer
            .saturating_add(image.layers(range.layer, range.layers));
    let whole = mips == (0..source.mip_levels()) && layers == (0..source.array_length());
    let texture = if whole
        && kind == source.texture_type()
        && pixel == source.pixel_format()
        && swizzle == Swizzle::IDENTITY
    {
        Arc::clone(source)
    } else {
        Arc::new(source.new_swizzled_view(pixel, kind, mips.clone(), layers.clone(), swizzle)?)
    };
    let single = mips.len() == 1
        && layers.len() == 1
        && swizzle == Swizzle::IDENTITY
        && matches!(kind, TextureType::D2 | TextureType::D2Multisample);
    let drawable = source.usage().contains(TextureUsage::RENDER_TARGET) && !stencil;
    let attachment = if drawable && !single && kind != TextureType::D3 {
        let flat = if source.sample_count() > 1 {
            TextureType::D2Multisample
        } else {
            TextureType::D2
        };
        let view = source.new_texture_view_range(
            entry.pixel,
            flat,
            mips.start..mips.start.saturating_add(1),
            layers.start..layers.start.saturating_add(1),
        )?;
        Some(Arc::new(view))
    } else {
        None
    };
    Ok(ImageView {
        texture,
        attachment,
    })
}

/// A `VkComponentMapping`, on top of the exchange the format itself needs.
fn component_mapping(mapping: [u32; 4], format: [Swizzle; 4]) -> [Swizzle; 4] {
    let channel = |index: usize| format.get(index).copied().unwrap_or(Swizzle::Zero);
    let mut result = format;
    for (index, (slot, component)) in result.iter_mut().zip(mapping).enumerate() {
        *slot = match component {
            1 => Swizzle::Zero,
            2 => Swizzle::One,
            3 => channel(0),
            4 => channel(1),
            5 => channel(2),
            6 => channel(3),
            // `VK_COMPONENT_SWIZZLE_IDENTITY`.
            _ => channel(index),
        };
    }
    result
}

/// Handles `vulkan-1.dll!vkCreateSampler`.
pub(crate) fn handle_vk_create_sampler(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let (info, out) = (arg(ctx.engine, 1)?, arg(ctx.engine, 3)?);
    let info = Fields::<80>::read(ctx.engine, info)?;
    let Some(gpu) = crate::gpu::shared_gpu() else {
        return finish_result(ctx, VK_ERROR_OUT_OF_DEVICE_MEMORY);
    };
    match SamplerState::new(gpu.device(), &sampler(&info)) {
        Ok(sampler) => {
            let state = ctx.state.vulkan();
            let id = state.next_id();
            state.samplers.insert(id, Arc::new(sampler));
            finish_with_id(ctx, out, id)
        }
        Err(error) => {
            tracing::warn!(target: "wiegui", %error, "vkCreateSampler");
            finish_result(ctx, VK_ERROR_OUT_OF_DEVICE_MEMORY)
        }
    }
}

/// `VkSamplerCreateInfo` for Metal, which has no level-of-detail bias.
fn sampler(info: &Fields<80>) -> SamplerDescriptor {
    let filter = |value: u32| {
        if value == 0 {
            Filter::Nearest
        } else {
            Filter::Linear
        }
    };
    let address = |value: u32| match value {
        0 => AddressMode::Repeat,
        1 => AddressMode::MirrorRepeat,
        3 => AddressMode::ClampToBorderColor,
        _ => AddressMode::ClampToEdge,
    };
    let unnormalized = info.u32(76) != 0;
    let mip = match info.u32(28) {
        _ if unnormalized => MipFilter::NotMipmapped,
        0 => MipFilter::Nearest,
        _ => MipFilter::Linear,
    };
    let lod_min = info.f32(64).max(0.0);
    let mut result = SamplerDescriptor::default()
        .with_min_filter(filter(info.u32(24)))
        .with_mag_filter(filter(info.u32(20)))
        .with_mip_filter(mip)
        .with_address_mode_uvw(
            address(info.u32(32)),
            address(info.u32(36)),
            address(info.u32(40)),
        )
        .with_lod_range(lod_min, info.f32(68).max(lod_min))
        .with_border_color(match info.u32(72) {
            0 | 1 => BorderColor::TransparentBlack,
            2 | 3 => BorderColor::OpaqueBlack,
            _ => BorderColor::OpaqueWhite,
        })
        .with_normalized_coordinates(!unnormalized);
    if info.u32(48) != 0 {
        // Within 1..=16 whatever the guest asked for.
        let anisotropy = [16_u32, 8, 4, 2];
        let asked = info.f32(52);
        let level = anisotropy
            .into_iter()
            .find(|level| asked >= f32::from(u16::try_from(*level).unwrap_or(1)));
        result = result.with_max_anisotropy(level.unwrap_or(1));
    }
    if info.u32(56) != 0 {
        result = result.with_compare(match info.u32(60) {
            0 => CompareFunction::Never,
            1 => CompareFunction::Less,
            2 => CompareFunction::Equal,
            3 => CompareFunction::LessEqual,
            4 => CompareFunction::Greater,
            5 => CompareFunction::NotEqual,
            6 => CompareFunction::GreaterEqual,
            _ => CompareFunction::Always,
        });
    }
    result
}

#[cfg(test)]
mod tests {
    use super::{Swizzle, component_mapping};

    /// The guest's mapping reads through the exchange the format needs.
    #[test]
    fn a_component_mapping_composes_with_the_format() {
        let bgra = [Swizzle::Blue, Swizzle::Green, Swizzle::Red, Swizzle::Alpha];
        assert_eq!(component_mapping([0; 4], bgra), bgra);
        assert_eq!(
            component_mapping([5, 4, 3, 2], bgra),
            [Swizzle::Red, Swizzle::Green, Swizzle::Blue, Swizzle::One]
        );
        assert_eq!(
            component_mapping([6, 1, 0, 0], Swizzle::IDENTITY),
            [Swizzle::Alpha, Swizzle::Zero, Swizzle::Blue, Swizzle::Alpha]
        );
    }
}
