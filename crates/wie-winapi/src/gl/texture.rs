//! Texture objects and samplers.
//!
//! OpenGL gives the levels of a texture one by one, Metal wants them all at the
//! start. So a texture begins with the levels it was given and is replaced by one
//! with the whole chain when a further one comes.

use std::collections::HashMap;
use std::sync::Arc;

use safe_metal::blit::TextureRegion;
use safe_metal::sampler::{
    AddressMode, BorderColor, CompareFunction, Filter, MipFilter, SamplerDescriptor, SamplerState,
};
use safe_metal::texture::{
    PixelFormat, Swizzle, Texture as MetalTexture, TextureDescriptor, TextureType,
};

use super::encode::{Recorder, Work};
use super::pixels::{Base, Format};
use super::state::Objects;
use super::{GL_TEXTURE_1D_ARRAY, GL_TEXTURE_2D_ARRAY, GL_TEXTURE_3D, GL_TEXTURE_CUBE_MAP};
use crate::vulkan::format::{Numeric, numeric};

/// `GL_MAX_TEXTURE_SIZE`.
pub(super) const LARGEST: u32 = 16384;
/// `GL_MAX_3D_TEXTURE_SIZE` and `GL_MAX_ARRAY_TEXTURE_LAYERS`.
pub(super) const DEEPEST: u32 = 2048;

const GL_NEAREST: u32 = 0x2600;
const GL_COMPARE_REF_TO_TEXTURE: u32 = 0x884E;

/// How a texture is read. Floats are kept as bits: it is the key of a cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct Params {
    pub(super) min: u32,
    pub(super) mag: u32,
    pub(super) wrap: [u32; 3],
    pub(super) border: [u32; 4],
    pub(super) lod: [u32; 2],
    pub(super) anisotropy: u32,
    pub(super) compare: u32,
    pub(super) function: u32,
}

impl Default for Params {
    fn default() -> Self {
        Self {
            min: 0x2702,
            mag: 0x2601,
            wrap: [0x2901; 3],
            border: [0; 4],
            lod: [(-1000.0_f32).to_bits(), 1000.0_f32.to_bits()],
            anisotropy: 1.0_f32.to_bits(),
            compare: 0,
            function: 0x0203,
        }
    }
}

impl Params {
    /// Set what `name` says; `false` when it says nothing of a sampler.
    pub(super) fn set(&mut self, name: u32, values: [f64; 4]) -> bool {
        let word = whole(values[0]);
        match name {
            0x2800 => self.mag = word,
            0x2801 => self.min = word,
            0x2802 => self.wrap[0] = word,
            0x2803 => self.wrap[1] = word,
            0x8072 => self.wrap[2] = word,
            0x1004 => self.border = values.map(|value| narrow(value).to_bits()),
            0x813A => self.lod[0] = narrow(values[0]).to_bits(),
            0x813B => self.lod[1] = narrow(values[0]).to_bits(),
            0x84FE => self.anisotropy = narrow(values[0]).to_bits(),
            0x884C => self.compare = word,
            0x884D => self.function = word,
            // `GL_TEXTURE_LOD_BIAS`, which Metal has not, and the priority.
            0x8501 | 0x8066 => {}
            _ => return false,
        }
        true
    }

    pub(super) fn get(&self, name: u32) -> Option<Vec<f64>> {
        let float = |bits: u32| f64::from(f32::from_bits(bits));
        Some(match name {
            0x2800 => vec![self.mag.into()],
            0x2801 => vec![self.min.into()],
            0x2802 => vec![self.wrap[0].into()],
            0x2803 => vec![self.wrap[1].into()],
            0x8072 => vec![self.wrap[2].into()],
            0x1004 => self.border.iter().map(|bits| float(*bits)).collect(),
            0x813A => vec![float(self.lod[0])],
            0x813B => vec![float(self.lod[1])],
            0x84FE => vec![float(self.anisotropy)],
            0x884C => vec![self.compare.into()],
            0x884D => vec![self.function.into()],
            0x8501 => vec![0.0],
            _ => return None,
        })
    }
}

/// An enum that came as a number.
#[expect(
    clippy::cast_possible_truncation,
    clippy::as_conversions,
    reason = "the cast saturates; what is out of range is no enum"
)]
pub(super) fn whole(value: f64) -> u32 {
    (value.round() as i64 as i32).cast_unsigned()
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::as_conversions,
    reason = "OpenGL keeps these as floats"
)]
pub(super) fn narrow(value: f64) -> f32 {
    value as f32
}

pub(super) fn compare(function: u32) -> CompareFunction {
    match function {
        0x0200 => CompareFunction::Never,
        0x0201 => CompareFunction::Less,
        0x0202 => CompareFunction::Equal,
        0x0203 => CompareFunction::LessEqual,
        0x0204 => CompareFunction::Greater,
        0x0205 => CompareFunction::NotEqual,
        0x0206 => CompareFunction::GreaterEqual,
        _ => CompareFunction::Always,
    }
}

/// A texture object, or a renderbuffer: that is a texture nothing samples.
#[derive(Debug, Default)]
pub(super) struct Texture {
    pub(super) target: u32,
    pub(super) format: Option<Format>,
    /// The first level: width, height, and the depth or the number of layers.
    pub(super) size: [u32; 3],
    pub(super) texture: Option<Arc<MetalTexture>>,
    /// One bit for each level that was given.
    pub(super) defined: u32,
    pub(super) params: Params,
    /// The first and last level that are read.
    pub(super) levels: [u32; 2],
    pub(super) swizzle: [u32; 4],
    view: Option<Arc<MetalTexture>>,
    attachments: HashMap<(u32, u32, bool), Arc<MetalTexture>>,
}

/// The part of a size that is left at a level.
fn at_level(size: u32, level: u32) -> u32 {
    size.checked_shr(level).unwrap_or(0).max(1)
}

/// The format a texture that decodes sRGB has without that.
fn linear(pixel: PixelFormat) -> PixelFormat {
    match pixel {
        PixelFormat::Rgba8UnormSrgb => PixelFormat::Rgba8Unorm,
        PixelFormat::Bgra8UnormSrgb => PixelFormat::Bgra8Unorm,
        pixel => pixel,
    }
}

/// Whether Apple's GPUs can blend texels of a format.
fn is_filterable(pixel: PixelFormat) -> bool {
    use PixelFormat as P;
    numeric(pixel) == Numeric::Float
        && !matches!(pixel, P::R32Float | P::Rg32Float | P::Rgba32Float)
}

/// Create a texture that draws and copies can use.
pub(super) fn create(
    format: Format,
    shape: &TextureDescriptor,
) -> safe_metal::Result<MetalTexture> {
    let entry = crate::vulkan::format::Format {
        pixel: format.pixel,
        swizzle: Swizzle::IDENTITY,
    };
    let mutable = linear(format.pixel) != format.pixel;
    crate::vulkan::image::create_texture(entry, shape, 0, mutable)
}

impl Texture {
    pub(super) fn new(target: u32) -> Self {
        let mut params = Params::default();
        if target == super::GL_TEXTURE_RECTANGLE {
            params.min = 0x2601;
            params.wrap = [0x812F; 3];
        }
        Self {
            target,
            params,
            levels: [0, 1000],
            swizzle: [0x1903, 0x1904, 0x1905, 0x1906],
            ..Self::default()
        }
    }

    /// Whether the third size counts layers and not depth.
    pub(super) const fn is_layered(&self) -> bool {
        self.target != GL_TEXTURE_3D
    }

    /// The size of a level.
    pub(super) fn level(&self, level: u32) -> [u32; 3] {
        let [width, height, depth] = self.size;
        // The second size of a one-dimensional array was made its layers.
        let depth = if self.is_layered() {
            depth
        } else {
            at_level(depth, level)
        };
        [at_level(width, level), at_level(height, level), depth]
    }

    pub(super) const fn is_defined(&self, level: u32) -> bool {
        level < 32 && self.defined & (1 << level) != 0
    }

    fn allocate(&self, format: Format, size: [u32; 3], levels: u32) -> Option<Arc<MetalTexture>> {
        let [width, height, depth] = size;
        let shape = TextureDescriptor::new(width, height, format.pixel).with_mip_levels(levels);
        let shape = match self.target {
            GL_TEXTURE_3D => shape.with_texture_type(TextureType::D3).with_depth(depth),
            // A cube is an array that is read as one.
            GL_TEXTURE_2D_ARRAY | GL_TEXTURE_1D_ARRAY | GL_TEXTURE_CUBE_MAP => shape
                .with_texture_type(TextureType::D2Array)
                .with_array_length(depth),
            _ => shape,
        };
        match create(format, &shape) {
            Ok(texture) => Some(Arc::new(texture)),
            Err(error) => {
                tracing::warn!(target: "wiegui", %error, ?format, ?size, levels, "OpenGL: no texture");
                None
            }
        }
    }

    fn replace(&mut self, texture: Option<Arc<MetalTexture>>) {
        self.texture = texture;
        self.view = None;
        self.attachments.clear();
    }

    /// Give a level its size and format. Its texels are not set.
    pub(super) fn define(
        &mut self,
        recorder: &mut Recorder,
        level: u32,
        format: Format,
        size: [u32; 3],
    ) -> bool {
        let same = self.texture.is_some() && self.format == Some(format);
        if !same || self.level(level) != size {
            if same && level > 0 && self.is_defined(0) {
                tracing::warn!(target: "wiegui", level, ?size, first = ?self.size, "OpenGL: a level of another size");
                return false;
            }
            let [width, height, depth] = size;
            let depth = if self.is_layered() {
                depth
            } else {
                depth << level
            };
            self.size = [width << level, height << level, depth];
            self.format = Some(format);
            self.defined = 0;
            let made = self.allocate(format, self.size, 1);
            self.replace(made);
        }
        if level > 0 {
            self.grow(recorder);
        }
        self.defined |= 1_u32.checked_shl(level).unwrap_or(0);
        self.view = None;
        self.texture.is_some()
    }

    /// Make room for the whole chain of levels.
    pub(super) fn grow(&mut self, recorder: &mut Recorder) {
        let (Some(old), Some(format)) = (self.texture.clone(), self.format) else {
            return;
        };
        let [width, height, depth] = self.size;
        let depth = if self.is_layered() { 1 } else { depth };
        let levels = 32 - width.max(height).max(depth).leading_zeros();
        if old.mip_levels() >= levels {
            return;
        }
        let Some(new) = self.allocate(format, self.size, levels) else {
            return;
        };
        for level in (0..old.mip_levels()).filter(|level| self.is_defined(*level)) {
            let [width, height, depth] = self.level(level);
            let layers = if self.is_layered() { depth } else { 1 };
            for slice in 0..layers {
                recorder.work(Work::CopyTexture {
                    src: Arc::clone(&old),
                    region: TextureRegion {
                        slice,
                        mip: level,
                        origin: [0; 3],
                        size: [width, height, if self.is_layered() { 1 } else { depth }],
                    },
                    dst: Arc::clone(&new),
                    slice,
                    mip: level,
                    origin: [0; 3],
                });
            }
        }
        self.replace(Some(new));
    }

    /// `glGenerateMipmap`.
    pub(super) fn generate(&mut self, recorder: &mut Recorder) -> bool {
        let Some(format) = self.format.filter(|_| self.is_defined(0)) else {
            return false;
        };
        let pixel = format.pixel;
        if format.is_depth_stencil() || pixel.is_compressed() || !is_filterable(pixel) {
            return numeric(pixel) == Numeric::Float;
        }
        self.grow(recorder);
        if let Some(texture) = &self.texture {
            if texture.mip_levels() > 1 {
                recorder.work(Work::Mipmaps(Arc::clone(texture)));
            }
            self.defined = u32::MAX >> (32 - texture.mip_levels().clamp(1, 32));
        }
        self.view = None;
        true
    }

    /// Something the view depends on changed.
    pub(super) fn touch(&mut self) {
        self.view = None;
    }

    /// The texture as shaders read it, `None` when it has nothing to read.
    pub(super) fn sampled(&mut self) -> Option<Arc<MetalTexture>> {
        if let Some(view) = &self.view {
            return Some(Arc::clone(view));
        }
        let (texture, format) = (self.texture.as_ref()?, self.format?);
        let [first, last] = self.levels;
        let mut end = first;
        while end <= last && end < texture.mip_levels() && self.is_defined(end) {
            end = end.saturating_add(1);
        }
        if end == first {
            return None;
        }
        let kind = match self.target {
            GL_TEXTURE_CUBE_MAP => TextureType::Cube,
            _ => texture.texture_type(),
        };
        let own = format.swizzle();
        let swizzle = self.swizzle.map(|channel| match channel {
            0x1903 => own[0],
            0x1904 => own[1],
            0x1905 => own[2],
            0x1906 => own[3],
            1 => Swizzle::One,
            _ => Swizzle::Zero,
        });
        let layers = 0..texture.array_length();
        let whole = first == 0 && end == texture.mip_levels();
        let view = if whole && kind == texture.texture_type() && swizzle == Swizzle::IDENTITY {
            Arc::clone(texture)
        } else {
            let view = texture.new_swizzled_view(format.pixel, kind, first..end, layers, swizzle);
            match view {
                Ok(view) => Arc::new(view),
                Err(error) => {
                    tracing::warn!(target: "wiegui", %error, ?format, "OpenGL: no view");
                    return None;
                }
            }
        };
        self.view = Some(Arc::clone(&view));
        Some(view)
    }

    /// One level and layer to draw into or copy from.
    // shortcut: not of a 3D texture, whose planes Metal has no view for; give
    // `Target` a plane once a program draws into one.
    pub(super) fn attachment(
        &mut self,
        level: u32,
        layer: u32,
        srgb: bool,
    ) -> Option<Arc<MetalTexture>> {
        let texture = self.texture.as_ref()?;
        let known = self.attachments.get(&(level, layer, srgb));
        if let Some(known) = known {
            return Some(Arc::clone(known));
        }
        let pixel = texture.pixel_format();
        let pixel = if srgb { pixel } else { linear(pixel) };
        let flat = texture.texture_type() == TextureType::D2 && texture.mip_levels() == 1;
        let view = if flat && pixel == texture.pixel_format() && (level, layer) == (0, 0) {
            Arc::clone(texture)
        } else {
            let (levels, layers) = (level..level.checked_add(1)?, layer..layer.checked_add(1)?);
            let view = texture.new_texture_view_range(pixel, TextureType::D2, levels, layers);
            Arc::new(view.ok()?)
        };
        let _new = self
            .attachments
            .insert((level, layer, srgb), Arc::clone(&view));
        Some(view)
    }
}

impl Objects {
    /// The sampler for a texture: the one of its unit, or its own parameters.
    pub(super) fn sampler(&mut self, name: u32, sampler: u32) -> Option<Arc<SamplerState>> {
        let texture = self.textures.get(&name);
        let format = texture.and_then(|texture| texture.format);
        let params = self.samplers.get(&sampler).copied();
        let mut params = params
            .or(texture.map(|texture| texture.params))
            .unwrap_or_default();
        if !format.is_some_and(|format| matches!(format.base, Base::Depth | Base::DepthStencil)) {
            params.compare = 0;
        }
        let filtered = format.is_none_or(|format| is_filterable(format.pixel));
        if let Some(known) = self.sampler_states.get(&(params, filtered)) {
            return Some(Arc::clone(known));
        }
        let gpu = crate::gpu::shared_gpu()?;
        match SamplerState::new(gpu.device(), &descriptor(&params, filtered)) {
            Ok(made) => {
                let made = Arc::new(made);
                let _new = self
                    .sampler_states
                    .insert((params, filtered), Arc::clone(&made));
                Some(made)
            }
            Err(error) => {
                tracing::warn!(target: "wiegui", %error, ?params, "OpenGL: no sampler");
                None
            }
        }
    }

    /// What is read where there is no complete texture: opaque black.
    pub(super) fn black(&mut self, target: u32) -> Option<Arc<MetalTexture>> {
        if let Some(known) = self.black.get(&target) {
            return Some(Arc::clone(known));
        }
        let mut texture = Texture::new(target);
        let format = super::pixels::format(0x8058, super::pixels::GL_UNSIGNED_BYTE)?;
        let layers = if target == GL_TEXTURE_CUBE_MAP { 6 } else { 1 };
        if !texture.define(&mut self.recorder, 0, format, [1, 1, layers]) {
            return None;
        }
        let storage = texture.texture.clone()?;
        let texels = [0, 0, 0, 0xFF].repeat(usize::try_from(layers).ok()?);
        let place = ([0; 3], [1, 1, layers]);
        let whole = safe_metal::blit::Aspect::Whole;
        self.upload(
            &storage,
            0,
            place,
            target != GL_TEXTURE_3D,
            (&texels, whole),
        );
        let view = texture.sampled()?;
        let _new = self.black.insert(target, Arc::clone(&view));
        Some(view)
    }
}

fn descriptor(params: &Params, filtered: bool) -> SamplerDescriptor {
    let filter = |linear: bool| {
        if linear && filtered {
            Filter::Linear
        } else {
            Filter::Nearest
        }
    };
    let address = |wrap: u32| match wrap {
        0x2901 => AddressMode::Repeat,
        0x8370 => AddressMode::MirrorRepeat,
        0x812D | 0x2900 => AddressMode::ClampToBorderColor,
        _ => AddressMode::ClampToEdge,
    };
    let mip = match params.min {
        0x2700 | 0x2701 => MipFilter::Nearest,
        0x2702 | 0x2703 if filtered => MipFilter::Linear,
        0x2702 | 0x2703 => MipFilter::Nearest,
        _ => MipFilter::NotMipmapped,
    };
    // Metal has three borders; take the nearest one.
    let [red, green, blue, alpha] = params.border.map(f32::from_bits);
    let border = if alpha < 0.5 {
        BorderColor::TransparentBlack
    } else if red + green + blue < 1.5 {
        BorderColor::OpaqueBlack
    } else {
        BorderColor::OpaqueWhite
    };
    let lowest = f32::from_bits(params.lod[0]).max(0.0);
    let highest = f32::from_bits(params.lod[1]).max(lowest);
    let [u, v, w] = params.wrap.map(address);
    let nearest = matches!(params.min, GL_NEAREST | 0x2700 | 0x2702) || params.mag == GL_NEAREST;
    let anisotropy = f32::from_bits(params.anisotropy).clamp(1.0, 16.0);
    // Metal would blend texels of a texture that asks for none.
    let anisotropy = if nearest || !filtered {
        1.0
    } else {
        anisotropy
    };
    let result = SamplerDescriptor::default()
        .with_min_filter(filter(!matches!(params.min, GL_NEAREST | 0x2700 | 0x2702)))
        .with_mag_filter(filter(params.mag != GL_NEAREST))
        .with_mip_filter(mip)
        .with_address_mode_uvw(u, v, w)
        .with_border_color(border)
        .with_max_anisotropy(whole(anisotropy.into()))
        .with_lod_range(lowest, highest);
    if params.compare == GL_COMPARE_REF_TO_TEXTURE {
        result.with_compare(compare(params.function))
    } else {
        result
    }
}
