//! The two renderers behind a Direct2D render target: a real Metal path
//! (`safe-metal`, MSL 3.0) and a CPU rasterizer that is both the headless
//! fallback and the reference the GPU path is measured against.
//!
//! ## What a draw is
//!
//! A draw is a triangle list in device pixels plus a [`Paint`] resolved to
//! device space. Everything above this module — brushes, gradients, bitmaps,
//! glyph masks, effect output — resolves to one of the five paints, so a new
//! paint source is added here once and both renderers gain it.
//!
//! ## The CPU rasterizer
//!
//! Coverage is 4×4 subsamples per pixel, accumulated over the union of the
//! triangles, then composited with premultiplied `over`. Antialiasing is the
//! sampled coverage itself, which is why a half-covered edge blends to exactly
//! half — the property the tests pin.
//!
//! ## The Metal path
//!
//! One vertex function transforms device pixels to clip space and one fragment
//! function switches on a mode uniform, so a frame stays at a single pipeline.
//! A flush draws into a cleared multisampled texture, resolves it, reads it back
//! and lays it over the target's pixels — `Bgra8Unorm` throughout, so a readback
//! word is the same premultiplied `0xAARRGGBB` word the CPU rasterizer writes
//! and `crate::present` masks down to `0RGB`.

use std::sync::Arc;

use super::Point;
use super::brush::GradientStop;

/// `D2D1_ANTIALIAS_MODE_PER_PRIMITIVE` subsamples per axis.
const SUBSAMPLES: u32 = 4;

/// Stop table resolution the GPU path bakes into a 1D texture: one texel per
/// 1/255th of the gradient, which is where a gradient band is invisible.
pub(crate) const STOP_TABLE_LEN: u32 = 256;

/// The paint a draw composites.
#[derive(Debug, Clone)]
pub(crate) enum Paint {
    /// One premultiplied colour.
    Solid(u32),
    /// A linear gradient between two device-space points.
    Linear {
        start: Point,
        end: Point,
        stops: Vec<GradientStop>,
    },
    /// A radial gradient about a device-space centre with two radii.
    Radial {
        center: Point,
        radius_x: f32,
        radius_y: f32,
        stops: Vec<GradientStop>,
    },
    /// A premultiplied bitmap, sampled in device space from `origin`.
    Bitmap {
        origin: Point,
        width: u32,
        height: u32,
        extend: u32,
        pixels: Arc<Vec<u32>>,
    },
    /// A glyph alpha mask multiplied by a colour — what a glyph run paints.
    Glyph {
        origin: Point,
        width: u32,
        height: u32,
        color: u32,
        coverage: Arc<Vec<u8>>,
    },
}

impl Paint {
    /// The premultiplied colour this paint contributes at device pixel
    /// `(x, y)`.
    #[must_use]
    pub(crate) fn argb_at(&self, x: i32, y: i32) -> u32 {
        match self {
            Self::Solid(color) => *color,
            Self::Linear { start, end, stops } => {
                let dx = end.x - start.x;
                let dy = end.y - start.y;
                let length_squared = dx * dx + dy * dy;
                let t = if length_squared <= f32::EPSILON {
                    0.0
                } else {
                    ((x as f32 - start.x) * dx + (y as f32 - start.y) * dy) / length_squared
                };
                super::brush::sample_stops(stops, t, 1.0)
            }
            Self::Radial {
                center,
                radius_x,
                radius_y,
                stops,
            } => {
                let dx = if radius_x.abs() <= f32::EPSILON {
                    0.0
                } else {
                    (x as f32 - center.x) / radius_x
                };
                let dy = if radius_y.abs() <= f32::EPSILON {
                    0.0
                } else {
                    (y as f32 - center.y) / radius_y
                };
                super::brush::sample_stops(stops, (dx * dx + dy * dy).sqrt(), 1.0)
            }
            Self::Bitmap {
                origin,
                width,
                height,
                extend,
                pixels,
            } => {
                if *width == 0 || *height == 0 {
                    return 0;
                }
                let record = super::brush::BitmapRecord {
                    iface: super::IFACE_BITMAP,
                    factory: 0,
                    width: *width,
                    height: *height,
                    dpi_x: 96.0,
                    dpi_y: 96.0,
                    pixels: Arc::clone(pixels),
                };
                record.texel(
                    i64::from(x) - origin.x as i64,
                    i64::from(y) - origin.y as i64,
                    *extend,
                )
            }
            Self::Glyph {
                origin,
                width,
                height,
                color,
                coverage,
            } => {
                let tx = i64::from(x) - origin.x as i64;
                let ty = i64::from(y) - origin.y as i64;
                if tx < 0 || ty < 0 || tx >= i64::from(*width) || ty >= i64::from(*height) {
                    return 0;
                }
                let index = (ty as usize)
                    .saturating_mul(*width as usize)
                    .saturating_add(tx as usize);
                match coverage.get(index).copied() {
                    Some(alpha) if alpha > 0 => modulate(*color, alpha),
                    _ => 0,
                }
            }
        }
    }

    /// The paint's kind, as the uniform the fragment shader switches on.
    #[must_use]
    pub(crate) fn mode(&self) -> u32 {
        match self {
            Self::Solid(_) => 0,
            Self::Linear { .. } => 1,
            Self::Radial { .. } => 2,
            Self::Bitmap { .. } => 3,
            Self::Glyph { .. } => 4,
        }
    }

    /// The stop table this paint samples, if it has one.
    #[must_use]
    pub(crate) fn stops(&self) -> Option<&[GradientStop]> {
        match self {
            Self::Linear { stops, .. } | Self::Radial { stops, .. } => Some(stops),
            _ => None,
        }
    }
}

/// Multiply a premultiplied colour by an 8-bit coverage/alpha.
#[must_use]
pub(crate) fn modulate(color: u32, alpha: u8) -> u32 {
    if alpha == 255 {
        return color;
    }
    let scale = f32::from(alpha) / 255.0;
    let channel = |shift: u32| -> u32 {
        let value = (color >> shift) & 0xFF;
        (((value as f32) * scale).round() as u32) & 0xFF
    };
    (channel(24) << 24) | (channel(16) << 16) | (channel(8) << 8) | channel(0)
}

/// One draw: a triangle list, its paint, and the axis-aligned clip in force.
#[derive(Debug, Clone)]
pub(crate) struct DrawOp {
    pub(crate) triangles: Vec<[Point; 3]>,
    pub(crate) paint: Paint,
    pub(crate) clip: Option<(i32, i32, i32, i32)>,
}

impl DrawOp {
    /// The device bounds of the triangle list, intersected with the clip.
    #[must_use]
    pub(crate) fn bounds(&self) -> (i32, i32, i32, i32) {
        let mut left = f32::INFINITY;
        let mut top = f32::INFINITY;
        let mut right = f32::NEG_INFINITY;
        let mut bottom = f32::NEG_INFINITY;
        for point in self.triangles.iter().flatten() {
            left = left.min(point.x);
            top = top.min(point.y);
            right = right.max(point.x);
            bottom = bottom.max(point.y);
        }
        if !left.is_finite() || !top.is_finite() || !right.is_finite() || !bottom.is_finite() {
            return (0, 0, 0, 0);
        }
        let mut rect = (
            left.floor() as i32,
            top.floor() as i32,
            right.ceil() as i32,
            bottom.ceil() as i32,
        );
        if let Some(clip) = self.clip {
            rect = (
                rect.0.max(clip.0),
                rect.1.max(clip.1),
                rect.2.min(clip.2),
                rect.3.min(clip.3),
            );
        }
        if rect.2 <= rect.0 || rect.3 <= rect.1 {
            return (0, 0, 0, 0);
        }
        rect
    }
}

// ── the CPU rasterizer ─────────────────────────────────────────────────────

/// Rasterize `ops` into `buffer` (`width * height` premultiplied words).
pub(crate) fn rasterize(buffer: &mut [u32], width: u32, height: u32, ops: &[DrawOp]) {
    let width_i = i32::try_from(width).unwrap_or(0);
    let height_i = i32::try_from(height).unwrap_or(0);
    for op in ops {
        let (left, top, right, bottom) = op.bounds();
        if right <= left || bottom <= top {
            continue;
        }
        let (left, top) = (left.max(0), top.max(0));
        let (right, bottom) = (right.min(width_i), bottom.min(height_i));
        let samples = covered_samples(&op.triangles, (left, top, right, bottom));
        let pixels = (top..bottom).flat_map(|y| (left..right).map(move |x| (x, y)));
        for (covered, (x, y)) in samples.into_iter().zip(pixels) {
            if covered == 0 {
                continue;
            }
            let coverage = covered.count_ones() as f32 / (SUBSAMPLES * SUBSAMPLES) as f32;
            let alpha = (coverage * 255.0).round() as u8;
            let source = modulate(op.paint.argb_at(x, y), alpha);
            let index = (y as usize)
                .saturating_mul(width as usize)
                .saturating_add(x as usize);
            if let Some(slot) = buffer.get_mut(index) {
                *slot = over(source, *slot);
            }
        }
    }
}

/// For each pixel of `(left, top, right, bottom)`, row by row, one bit per
/// sample that the union of `triangles` covers.
///
/// Each sample counts once however many triangles cover it — adjacent triangles
/// sharing an edge must not double-count, or a filled path would darken along
/// its own seams. Every triangle is looked for inside its own box only: a line
/// of text is one draw of thousands of small triangles.
fn covered_samples(
    triangles: &[[Point; 3]],
    (left, top, right, bottom): (i32, i32, i32, i32),
) -> Vec<u16> {
    let extent = |from: i32, to: i32| usize::try_from(to.saturating_sub(from)).unwrap_or(0);
    let row_length = extent(left, right);
    let mut samples = vec![0_u16; row_length.saturating_mul(extent(top, bottom))];
    let step = 1.0 / SUBSAMPLES as f32;
    for triangle in triangles {
        let [a, b, c] = triangle;
        let (low_x, high_x) = (a.x.min(b.x).min(c.x), a.x.max(b.x).max(c.x));
        let (low_y, high_y) = (a.y.min(b.y).min(c.y), a.y.max(b.y).max(c.y));
        for y in top.max(low_y.floor() as i32)..bottom.min(high_y.ceil() as i32) {
            for x in left.max(low_x.floor() as i32)..right.min(high_x.ceil() as i32) {
                let index = extent(top, y) * row_length + extent(left, x);
                let Some(covered) = samples.get_mut(index) else {
                    continue;
                };
                for sample in 0..SUBSAMPLES * SUBSAMPLES {
                    let (row, column) = (sample / SUBSAMPLES, sample % SUBSAMPLES);
                    let point = Point::new(
                        x as f32 + (column as f32 + 0.5) * step,
                        y as f32 + (row as f32 + 0.5) * step,
                    );
                    if point_in_triangle(point, triangle) {
                        *covered |= 1 << sample;
                    }
                }
            }
        }
    }
    samples
}

/// Whether `point` is inside `triangle`, either winding.
#[must_use]
pub(crate) fn point_in_triangle(point: Point, triangle: &[Point; 3]) -> bool {
    let [a, b, c] = *triangle;
    let area = (b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x);
    if area.abs() <= f32::EPSILON {
        return false;
    }
    let sign = if area > 0.0 { 1.0 } else { -1.0 };
    let edge =
        |p: Point, q: Point| ((q.x - p.x) * (point.y - p.y) - (q.y - p.y) * (point.x - p.x)) * sign;
    edge(a, b) >= 0.0 && edge(b, c) >= 0.0 && edge(c, a) >= 0.0
}

/// Premultiplied `over`: `src + dst * (1 - src.alpha)`.
#[must_use]
pub(crate) fn over(source: u32, destination: u32) -> u32 {
    let src_alpha = (source >> 24) & 0xFF;
    if src_alpha == 0xFF {
        return source;
    }
    if src_alpha == 0 {
        return destination;
    }
    let inverse = 255 - src_alpha;
    let channel = |shift: u32| -> u32 {
        let src = (source >> shift) & 0xFF;
        let dst = (destination >> shift) & 0xFF;
        (src + (dst * inverse + 127) / 255).min(0xFF)
    };
    (channel(24) << 24) | (channel(16) << 16) | (channel(8) << 8) | channel(0)
}

/// Flatten a premultiplied word's alpha onto an opaque `0RGB` word — what
/// `crate::present` publishes.
#[must_use]
pub(crate) fn flatten_to_rgb(pixel: u32, background: u32) -> u32 {
    over(pixel, background | 0xFF00_0000) & 0x00FF_FFFF
}

// ── the Metal path ─────────────────────────────────────────────────────────

/// The Metal shading language 3.0 source the 2D draws compile from.
pub(crate) const SHADER_SOURCE: &str = r#"
#include <metal_stdlib>
using namespace metal;

struct D2DVertex {
    float2 position [[attribute(0)]];
};

struct D2DOut {
    float4 position [[position]];
    float2 pixel;
};

struct D2DParams {
    float4 color;      // solid colour, or a glyph run's colour (premultiplied)
    float4 p0;         // gradient start / radial centre / source origin
    float4 p1;         // gradient end, radii, or source size
    uint   mode;       // 0 solid, 1 linear, 2 radial, 3 bitmap, 4 glyph
    uint   extend;     // D2D1_EXTEND_MODE for a bitmap paint
    float2 to_clip;    // (2/width, 2/height), the y flip folded into the vertex
};

vertex D2DOut d2d_vertex(D2DVertex in [[stage_in]],
                         constant D2DParams &u [[buffer(1)]]) {
    D2DOut out;
    out.pixel = in.position;
    float2 clip = float2(in.position.x * u.to_clip.x - 1.0,
                         1.0 - in.position.y * u.to_clip.y);
    out.position = float4(clip, 0.0, 1.0);
    return out;
}

fragment float4 d2d_fragment(D2DOut in [[stage_in]],
                             constant D2DParams &u [[buffer(0)]],
                             texture2d<float> source [[texture(0)]],
                             sampler source_sampler [[sampler(0)]]) {
    if (u.mode == 0) {
        return u.color;
    }
    if (u.mode == 1) {
        float2 direction = u.p1.xy - u.p0.xy;
        float length2 = dot(direction, direction);
        float t = length2 > 1e-6 ? dot(in.pixel - u.p0.xy, direction) / length2 : 0.0;
        return source.sample(source_sampler, float2(clamp(t, 0.0, 1.0), 0.5));
    }
    if (u.mode == 2) {
        float2 delta = (in.pixel - u.p0.xy) / max(u.p1.xy, float2(1e-6));
        return source.sample(source_sampler, float2(clamp(length(delta), 0.0, 1.0), 0.5));
    }
    if (u.mode == 3) {
        float2 size = max(u.p1.xy, float2(1.0));
        float2 uv = (in.pixel - u.p0.xy) / size;
        if (u.extend == 1) {
            uv = fract(uv);
        } else if (u.extend == 2) {
            float2 period = float2(2.0);
            float2 wrapped = fmod(abs(uv), period);
            uv = min(wrapped, period - wrapped);
        } else {
            uv = clamp(uv, float2(0.0), float2(1.0 - 1e-4));
        }
        return source.sample(source_sampler, uv);
    }
    // Glyph mask: one coverage channel multiplied into the colour, both already
    // premultiplied.
    float2 uv = (in.pixel - u.p0.xy) / max(u.p1.xy, float2(1.0));
    float coverage = source.sample(source_sampler, uv).r;
    return float4(u.color.rgb * coverage, u.color.a * coverage);
}
"#;

/// The premultiplied-source-over factors the CPU rasterizer's [`over`]
/// implements.
#[cfg(target_os = "macos")]
fn source_over_blend() -> safe_metal::pipeline::BlendState {
    use safe_metal::pipeline::{BlendFactor, BlendOperation, BlendState};
    BlendState {
        src_rgb: BlendFactor::One,
        dst_rgb: BlendFactor::OneMinusSourceAlpha,
        rgb_op: BlendOperation::Add,
        src_alpha: BlendFactor::One,
        dst_alpha: BlendFactor::OneMinusSourceAlpha,
        alpha_op: BlendOperation::Add,
    }
}

/// The stop table baked to `STOP_TABLE_LEN` texels, in the `B,G,R,A` byte order
/// of the `Bgra8Unorm` texture the shader samples.
#[must_use]
pub(crate) fn stop_table_bytes(stops: &[GradientStop]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity((STOP_TABLE_LEN as usize) * 4);
    for index in 0..STOP_TABLE_LEN {
        let t = index as f32 / (STOP_TABLE_LEN - 1) as f32;
        let argb = super::brush::sample_stops(stops, t, 1.0);
        bytes.push((argb & 0xFF) as u8);
        bytes.push(((argb >> 8) & 0xFF) as u8);
        bytes.push(((argb >> 16) & 0xFF) as u8);
        bytes.push(((argb >> 24) & 0xFF) as u8);
    }
    bytes
}

/// Whether a Metal device exists in this process — what the tests branch on
/// before they assert on GPU pixels.
#[cfg(test)]
#[must_use]
pub(crate) fn gpu_available() -> bool {
    crate::gpu::shared_gpu().is_some()
}

#[cfg(target_os = "macos")]
pub(crate) use metal::MetalSurface;

#[cfg(target_os = "macos")]
mod metal {
    use std::sync::Arc;

    use safe_metal::buffer::Buffer;
    use safe_metal::device::Device;
    use safe_metal::library::Library;
    use safe_metal::pipeline::{
        ColorAttachment, PrimitiveTopology, RenderPipelineDescriptor, RenderPipelineState,
        VertexAttribute, VertexBufferLayout, VertexDescriptor, VertexFormat,
    };
    use safe_metal::render::{
        ColorAttachment as PassColorAttachment, ColorLoad, PrimitiveType, RenderEncoder,
        RenderPassDescriptor, StoreAction, begin,
    };
    use safe_metal::sampler::{AddressMode, Filter, MipFilter, SamplerDescriptor, SamplerState};
    use safe_metal::texture::{
        PixelFormat, StorageMode, Texture, TextureDescriptor, TextureType, TextureUsage,
    };

    use super::{
        DrawOp, Paint, SHADER_SOURCE, STOP_TABLE_LEN, over, source_over_blend, stop_table_bytes,
    };
    use crate::gpu::GpuDevice;

    /// The per-draw uniform block the shaders read (`D2DParams`).
    ///
    /// `repr(C)` with the shader's own field order: five 16-byte vectors is 64
    /// bytes, which is what `set_fragment_bytes` and `set_vertex_bytes` copy.
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Params {
        color: [f32; 4],
        p0: [f32; 4],
        p1: [f32; 4],
        mode: u32,
        extend: u32,
        to_clip: [f32; 2],
    }

    impl Params {
        fn to_bytes(self) -> Vec<u8> {
            let mut bytes = Vec::with_capacity(64);
            for value in self
                .color
                .iter()
                .chain(self.p0.iter())
                .chain(self.p1.iter())
            {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
            bytes.extend_from_slice(&self.mode.to_le_bytes());
            bytes.extend_from_slice(&self.extend.to_le_bytes());
            for value in &self.to_clip {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
            bytes
        }
    }

    /// Unpack a premultiplied `0xAARRGGBB` word into the shader's `float4`.
    fn unpack(color: u32) -> [f32; 4] {
        let channel = |shift: u32| ((color >> shift) & 0xFF) as f32 / 255.0;
        [channel(16), channel(8), channel(0), channel(24)]
    }

    /// How many samples a pixel has on the GPU; every Metal device has 4.
    const GPU_SAMPLES: u32 = 4;

    /// A render target's GPU side: one `Bgra8Unorm` texture, the pipeline that
    /// draws into it, and the 1×1 white texture a solid paint binds.
    pub(crate) struct MetalSurface {
        device: Arc<GpuDevice>,
        texture: Texture,
        /// What the draws land in: it resolves into `texture`, which is where
        /// Direct2D's antialiased edges come from.
        samples: Texture,
        pipeline: RenderPipelineState,
        sampler: SamplerState,
        white: Texture,
        width: u32,
        height: u32,
    }

    impl std::fmt::Debug for MetalSurface {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("MetalSurface")
                .field("width", &self.width)
                .field("height", &self.height)
                .finish_non_exhaustive()
        }
    }

    impl MetalSurface {
        /// A surface for a `width`×`height` target, or `None` when the host has
        /// no Metal device or the size is not one Metal accepts.
        pub(crate) fn new(width: u32, height: u32) -> Option<Self> {
            let device = crate::gpu::shared_gpu()?;
            if width == 0 || height == 0 || width > device.max_texture_size_2d() {
                return None;
            }
            let raw = device.device();
            let descriptor = TextureDescriptor::new(width, height, PixelFormat::Bgra8Unorm)
                .with_storage_mode(StorageMode::Shared)
                .with_usage(TextureUsage::RENDER_TARGET | TextureUsage::SHADER_READ);
            let texture = Texture::new(raw, &descriptor).ok()?;
            let samples = TextureDescriptor::new(width, height, PixelFormat::Bgra8Unorm)
                .with_texture_type(TextureType::D2Multisample)
                .with_sample_count(GPU_SAMPLES)
                .with_storage_mode(StorageMode::Memoryless)
                .with_usage(TextureUsage::RENDER_TARGET);
            let samples = Texture::new(raw, &samples).ok()?;
            let white = make_texture(raw, 1, 1, PixelFormat::Bgra8Unorm, &[0xFF; 4]).ok()?;
            let library = Library::from_source(
                raw,
                SHADER_SOURCE,
                &safe_metal::library::CompileOptions::default(),
            )
            .ok()?;
            let vertex = library.function("d2d_vertex").ok()?;
            let fragment = library.function("d2d_fragment").ok()?;
            let vertex_descriptor = VertexDescriptor::new()
                .with_attribute(VertexAttribute::new(VertexFormat::Float2, 0, 0))
                .with_layout(VertexBufferLayout::new(0, 8));
            let pipeline_descriptor = RenderPipelineDescriptor::new(vertex)
                .with_fragment_function(fragment)
                .with_vertex_descriptor(vertex_descriptor)
                .with_primitive_topology(PrimitiveTopology::Triangle)
                .with_sample_count(GPU_SAMPLES)
                .with_color_attachment(
                    0,
                    ColorAttachment::new(PixelFormat::Bgra8Unorm)
                        .with_blending(source_over_blend()),
                );
            let pipeline = RenderPipelineState::new(raw, &pipeline_descriptor).ok()?;
            let sampler_descriptor = SamplerDescriptor::new()
                .with_min_filter(Filter::Linear)
                .with_mag_filter(Filter::Linear)
                .with_mip_filter(MipFilter::NotMipmapped)
                .with_address_mode(AddressMode::ClampToEdge);
            let sampler = SamplerState::new(raw, &sampler_descriptor).ok()?;
            Some(Self {
                device,
                texture,
                samples,
                pipeline,
                sampler,
                white,
                width,
                height,
            })
        }

        /// Draw `ops` over `base`.
        ///
        /// # Errors
        ///
        /// A texture readback, an encoder or a commit failed. The caller
        /// falls the target back to the CPU rasterizer, which is why the error is
        /// a plain string and not a new error type.
        pub(crate) fn render(&self, base: &mut [u32], ops: &[DrawOp]) -> Result<(), String> {
            let command_buffer = self
                .device
                .queue()
                .command_buffer()
                .map_err(|error| format!("command buffer: {error}"))?;
            {
                let mut pass = RenderPassDescriptor::new();
                let transparent = ColorLoad::Clear {
                    red: 0.0,
                    green: 0.0,
                    blue: 0.0,
                    alpha: 0.0,
                };
                let color = PassColorAttachment::new(&self.samples)
                    .with_load(transparent)
                    .with_resolve_texture(&self.texture)
                    .with_store(StoreAction::MultisampleResolve);
                pass.push_color(color)
                    .map_err(|error| format!("colour attachment: {error}"))?;
                let mut encoder = begin(&command_buffer, &pass)
                    .map_err(|error| format!("render pass: {error}"))?;
                for op in ops {
                    self.draw(&mut encoder, op)?;
                }
                let stats = encoder.end();
                crate::gpu::stats::add_encoder(
                    u64::from(stats.draws),
                    u64::from(stats.pipeline_switches),
                    u64::from(stats.redundant_skipped),
                );
            }
            let committed = command_buffer.commit();
            crate::gpu::stats::add_command_buffer();
            if let Some(error) = committed.error() {
                return Err(format!("commit: {error}"));
            }
            let _ = committed.wait_until_completed();
            self.read_back(base)
        }

        /// Read the surface back and lay it over `pixels`.
        fn read_back(&self, pixels: &mut [u32]) -> Result<(), String> {
            let mut bytes = vec![0_u8; pixels.len() * 4];
            self.texture
                .get_bytes(0, 0, 0, self.width, self.height, &mut bytes, self.width * 4)
                .map_err(|error| format!("texture readback: {error}"))?;
            for (index, pixel) in pixels.iter_mut().enumerate() {
                let start = index * 4;
                if let Some(slice) = bytes.get(start..start + 4) {
                    let mut word = [0_u8; 4];
                    word.copy_from_slice(slice);
                    *pixel = over(u32::from_le_bytes(word), *pixel);
                }
            }
            Ok(())
        }

        /// Issue one draw.
        fn draw(&self, encoder: &mut RenderEncoder<'_>, op: &DrawOp) -> Result<(), String> {
            let (left, top, right, bottom) = op.bounds();
            if right <= left || bottom <= top || op.triangles.is_empty() {
                return Ok(());
            }
            let mut vertices: Vec<u8> = Vec::with_capacity(op.triangles.len() * 24);
            for triangle in &op.triangles {
                for point in triangle {
                    vertices.extend_from_slice(&point.x.to_le_bytes());
                    vertices.extend_from_slice(&point.y.to_le_bytes());
                }
            }
            let mut params = Params {
                to_clip: [2.0 / self.width as f32, 2.0 / self.height as f32],
                mode: op.paint.mode(),
                ..Params::default()
            };
            match &op.paint {
                Paint::Solid(color) => params.color = unpack(*color),
                Paint::Linear { start, end, .. } => {
                    params.p0 = [start.x, start.y, 0.0, 0.0];
                    params.p1 = [end.x, end.y, 0.0, 0.0];
                }
                Paint::Radial {
                    center,
                    radius_x,
                    radius_y,
                    ..
                } => {
                    params.p0 = [center.x, center.y, 0.0, 0.0];
                    params.p1 = [radius_x.abs().max(1e-6), radius_y.abs().max(1e-6), 0.0, 0.0];
                }
                Paint::Bitmap {
                    origin,
                    width,
                    height,
                    extend,
                    ..
                } => {
                    params.p0 = [origin.x, origin.y, 0.0, 0.0];
                    params.p1 = [*width as f32, *height as f32, 0.0, 0.0];
                    params.extend = *extend;
                }
                Paint::Glyph {
                    origin,
                    width,
                    height,
                    color,
                    ..
                } => {
                    params.p0 = [origin.x, origin.y, 0.0, 0.0];
                    params.p1 = [*width as f32, *height as f32, 0.0, 0.0];
                    params.color = unpack(*color);
                }
            }
            let uniform = params.to_bytes();
            encoder
                .set_pipeline(&self.pipeline)
                .map_err(|error| format!("pipeline: {error}"))?;
            encoder
                .set_scissor(
                    u32::try_from(left.max(0)).unwrap_or(0),
                    u32::try_from(top.max(0)).unwrap_or(0),
                    u32::try_from(right.saturating_sub(left.max(0))).unwrap_or(0),
                    u32::try_from(bottom.saturating_sub(top.max(0))).unwrap_or(0),
                )
                .map_err(|error| format!("scissor: {error}"))?;
            // Not inline bytes: Metal limits those to 4 KB, about 170 vertices.
            // The command buffer keeps the buffer alive.
            let buffer = Buffer::new(
                self.device.device(),
                vertices.len() as u64,
                safe_metal::buffer::StorageMode::Shared,
            )
            .map_err(|error| format!("vertex buffer: {error}"))?;
            buffer
                .write_bytes(0, &vertices)
                .map_err(|error| format!("vertex data: {error}"))?;
            encoder
                .set_vertex_buffer(0, &buffer, 0)
                .map_err(|error| format!("vertex buffer: {error}"))?;
            encoder
                .set_vertex_bytes(1, &uniform)
                .map_err(|error| format!("vertex uniforms: {error}"))?;
            encoder
                .set_fragment_bytes(0, &uniform)
                .map_err(|error| format!("fragment uniforms: {error}"))?;
            // A solid paint binds the 1×1 white texture: the pipeline's fragment
            // function declares a texture argument, and Metal requires every
            // declared argument bound even on a branch that does not sample it.
            let source = self.source_texture(&op.paint);
            let bound = source.as_ref().unwrap_or(&self.white);
            encoder
                .set_fragment_texture(0, bound)
                .map_err(|error| format!("fragment texture: {error}"))?;
            encoder
                .set_fragment_sampler(0, &self.sampler)
                .map_err(|error| format!("fragment sampler: {error}"))?;
            encoder
                .draw_primitives(
                    PrimitiveType::Triangle,
                    0,
                    u32::try_from(op.triangles.len() * 3).unwrap_or(0),
                    1,
                    0,
                )
                .map_err(|error| format!("draw: {error}"))?;
            Ok(())
        }

        /// The texture a paint samples, built per draw from the paint's own
        /// texels.
        ///
        /// Per draw rather than cached: a stop table is 1 KiB and a glyph mask a
        /// few hundred bytes, both far below what a cache would save, and a cache
        /// keyed on paint identity would hold every bitmap a frame ever touched.
        fn source_texture(&self, paint: &Paint) -> Option<Texture> {
            let raw = self.device.device();
            match paint {
                Paint::Solid(_) => None,
                Paint::Linear { .. } | Paint::Radial { .. } => {
                    let bytes = stop_table_bytes(paint.stops().unwrap_or(&[]));
                    make_texture(raw, STOP_TABLE_LEN, 1, PixelFormat::Bgra8Unorm, &bytes).ok()
                }
                Paint::Bitmap {
                    width,
                    height,
                    pixels,
                    ..
                } => {
                    let mut bytes = Vec::with_capacity(pixels.len() * 4);
                    for pixel in pixels.iter() {
                        bytes.extend_from_slice(&pixel.to_le_bytes());
                    }
                    make_texture(raw, *width, *height, PixelFormat::Bgra8Unorm, &bytes).ok()
                }
                Paint::Glyph {
                    width,
                    height,
                    coverage,
                    ..
                } => make_texture(raw, *width, *height, PixelFormat::R8Unorm, coverage).ok(),
            }
        }
    }

    /// Create a shared-storage texture of `width`×`height` holding `bytes`.
    fn make_texture(
        device: &Device,
        width: u32,
        height: u32,
        format: PixelFormat,
        bytes: &[u8],
    ) -> safe_metal::Result<Texture> {
        let descriptor = TextureDescriptor::new(width, height, format)
            .with_storage_mode(StorageMode::Shared)
            .with_usage(TextureUsage::SHADER_READ);
        let texture = Texture::new(device, &descriptor)?;
        let row = width.saturating_mul(u32::from(bytes_per_pixel(format)));
        texture.replace_region(0, 0, 0, width, height, bytes, row.max(1))?;
        Ok(texture)
    }

    /// Bytes per pixel of the two formats this module creates.
    fn bytes_per_pixel(format: PixelFormat) -> u8 {
        match format {
            PixelFormat::R8Unorm => 1,
            _ => 4,
        }
    }
}

// ── the portable GPU target ────────────────────────────────────────────────

/// A render target's GPU side.
///
/// Portable on purpose: the type exists on every target so a render target's
/// record has one shape, and it simply reports `None` from [`GpuTarget::new`]
/// where `safe-metal` is empty (`safe-metal` is macOS-only). A failed draw is a
/// plain string — the caller logs it and falls back to the CPU rasterizer, which
/// is why there is no dedicated error type here.
pub(crate) struct GpuTarget {
    #[cfg(target_os = "macos")]
    surface: MetalSurface,
}

impl std::fmt::Debug for GpuTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GpuTarget").finish_non_exhaustive()
    }
}

impl GpuTarget {
    /// A GPU surface for a `width`×`height` target, or `None` when this host
    /// cannot render on the GPU.
    #[must_use]
    pub(crate) fn new(width: u32, height: u32) -> Option<Self> {
        #[cfg(target_os = "macos")]
        {
            MetalSurface::new(width, height).map(|surface| Self { surface })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (width, height);
            None
        }
    }

    /// Draw `ops` into `base`, which starts as the target's current pixels and
    /// ends as the GPU's result.
    ///
    /// # Errors
    ///
    /// The host has no GPU surface, or Metal refused a resource, an encoder or
    /// the commit.
    pub(crate) fn render(&self, base: &mut [u32], ops: &[DrawOp]) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        {
            self.surface.render(base, ops)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (base, ops);
            Err("no Metal device on this host".to_string())
        }
    }
}
