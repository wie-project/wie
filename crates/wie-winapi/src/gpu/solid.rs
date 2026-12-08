//! The colour-fill pipeline: how a rect clear paints into a render target, and
//! how a full clear that arrives mid-frame becomes geometry.
//!
//! A render pass's load action covers the whole attachment, so the *first* clear
//! of a frame needs no geometry at all (the renderer turns it into
//! `ColorLoad::Clear`). Everything after that is a fill: D3D9's
//! `Clear(count, pRects, …)` clears an arbitrary rect list, and a
//! `Clear(NULL, …)` that arrives once the frame has begun drawing must not
//! disturb the pixels already there. Each rect is one scissored full-viewport
//! triangle.
//!
//! The colour rides in the vertex data (three vertices written inline per clear
//! call, not per rect): Metal's `setVertexBytes` costs one 72-byte copy, and a
//! per-vertex attribute needs no argument buffer at all.

use safe_metal::Result;
use safe_metal::pipeline::{
    ColorAttachment, PrimitiveTopology, RenderPipelineDescriptor, RenderPipelineState,
    VertexAttribute, VertexBufferLayout, VertexDescriptor, VertexFormat,
};
use safe_metal::render::{PrimitiveType, RenderEncoder};
use safe_metal::texture::PixelFormat;

use super::target::TARGET_FORMAT;
use crate::gdi32::IRect;

/// Three vertices of `position.xy` + `color.rgba`, in clip space.
const VERTEX_FLOATS: usize = 6;
const VERTEX_COUNT: u32 = 3;

/// A fullscreen triangle whose fragment colour is the vertex colour.
///
/// Positions: `(-1,-1)`, `(3,-1)`, `(-1,3)` — the oversized triangle that covers
/// the whole viewport with one primitive, so no index buffer and no second
/// triangle are involved.
const FILL_SHADER: &str = r#"
#include <metal_stdlib>
using namespace metal;

struct FillVertex {
    float2 position [[attribute(0)]];
    float4 color [[attribute(1)]];
};

struct FillOut {
    float4 position [[position]];
    float4 color;
};

vertex FillOut fill_vertex(FillVertex in [[stage_in]]) {
    FillOut out;
    out.position = float4(in.position, 0.0, 1.0);
    out.color = in.color;
    return out;
}

fragment float4 fill_fragment(FillOut in [[stage_in]]) {
    return in.color;
}
"#;

/// The colour-fill pipeline, with a variant for a pass that also carries depth.
///
/// A pipeline states the formats of the attachments it will be bound to, and
/// `safe_metal` refuses a mismatch — so the pass's depth attachment (present
/// only when the frame's draws test depth) needs a matching declaration, even
/// though a clear never writes depth.
pub(crate) struct SolidFill {
    plain: RenderPipelineState,
    with_depth: RenderPipelineState,
}

impl std::fmt::Debug for SolidFill {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SolidFill")
            .field("with_depth", &true)
            .finish_non_exhaustive()
    }
}

impl SolidFill {
    /// Compile the pipeline pair on `device`.
    ///
    /// # Errors
    ///
    /// Metal refused the shader or one of the pipelines. Device level: one per
    /// process, like the device.
    pub(crate) fn new(
        device: &safe_metal::device::Device,
        depth_format: PixelFormat,
    ) -> Result<Self> {
        let library = safe_metal::library::Library::from_source(
            device,
            FILL_SHADER,
            &safe_metal::library::CompileOptions::default(),
        )?;
        let vertex_function = library.function("fill_vertex")?;
        let fragment_function = library.function("fill_fragment")?;
        let vertex_descriptor = VertexDescriptor::new()
            .with_attribute(VertexAttribute::new(VertexFormat::Float2, 0, 0))
            .with_attribute(VertexAttribute::new(VertexFormat::Float4, 8, 0))
            .with_layout(VertexBufferLayout::new(0, (VERTEX_FLOATS as u64) * 4));
        let build = |with_depth: bool| -> Result<RenderPipelineState> {
            let mut descriptor = RenderPipelineDescriptor::new(vertex_function.clone())
                .with_fragment_function(fragment_function.clone())
                .with_vertex_descriptor(vertex_descriptor.clone())
                .with_primitive_topology(PrimitiveTopology::Triangle)
                // No blending: a clear replaces the destination.
                .with_color_attachment(0, ColorAttachment::new(TARGET_FORMAT));
            if with_depth {
                descriptor = descriptor.with_depth_format(depth_format);
            }
            RenderPipelineState::new(device, &descriptor)
        };
        Ok(Self {
            plain: build(false)?,
            with_depth: build(true)?,
        })
    }

    /// Fill every rect in `rects` with the 0RGB `color`, clipped to
    /// `width`×`height`.
    ///
    /// The pass must have loaded its colour attachment and be bound to the
    /// target; this only adds draws. Rects outside the target clip to nothing
    /// and are skipped — a scissor wider than the attachment is a Metal
    /// validation error, and an empty scissor is not a portable rect.
    ///
    /// Returns how many draws it issued, so the frame's counters are exact.
    pub(crate) fn fill_rects(
        &self,
        encoder: &mut RenderEncoder<'_>,
        rects: &[IRect],
        width: u32,
        height: u32,
        color: u32,
        has_depth: bool,
    ) -> Result<u32> {
        let vertices = vertex_data(color);
        let target_w = i32::try_from(width).unwrap_or(i32::MAX);
        let target_h = i32::try_from(height).unwrap_or(i32::MAX);
        let mut drawn = 0_u32;
        for rect in rects {
            let (x, y, w, h) = clip_rect(*rect, target_w, target_h);
            if w == 0 || h == 0 {
                continue;
            }
            let pipeline = if has_depth {
                &self.with_depth
            } else {
                &self.plain
            };
            encoder.set_pipeline(pipeline)?;
            encoder.set_scissor(x, y, w, h)?;
            encoder.set_vertex_bytes(0, &vertices)?;
            encoder.draw_primitives(PrimitiveType::Triangle, 0, VERTEX_COUNT, 1, 0)?;
            drawn = drawn.saturating_add(1);
        }
        Ok(drawn)
    }
}

/// `rect` clipped to a `width`×`height` target, as `(x, y, w, h)` suitable for a
/// scissor rect (an empty rect is returned as zeros).
fn clip_rect(rect: IRect, width: i32, height: i32) -> (u32, u32, u32, u32) {
    let left = rect.left.max(0).min(width);
    let top = rect.top.max(0).min(height);
    let right = rect.right.max(0).min(width);
    let bottom = rect.bottom.max(0).min(height);
    let w = right.saturating_sub(left);
    let h = bottom.saturating_sub(top);
    (
        u32::try_from(left).unwrap_or(0),
        u32::try_from(top).unwrap_or(0),
        u32::try_from(w).unwrap_or(0),
        u32::try_from(h).unwrap_or(0),
    )
}

/// The three vertices of the fill triangle carrying `color`.
///
/// Three vertices, each `position.xy` then `color.rgba`: the colour is
/// duplicated rather than uniform-bound, which keeps the pipeline free of
/// argument buffers.
fn vertex_data(color: u32) -> [f32; VERTEX_FLOATS * VERTEX_COUNT as usize] {
    let channel = |shift: u32| {
        let byte = (color >> shift) & 0xFF;
        byte as f32 / 255.0
    };
    // 0RGB, so the alpha the clear writes is opaque: the target mirrors the CPU
    // backbuffer, where alpha carries no content and every consumer either
    // forces it or masks it away.
    let rgba = [channel(16), channel(8), channel(0), 1.0];
    let positions: [[f32; 2]; VERTEX_COUNT as usize] = [[-1.0, -1.0], [3.0, -1.0], [-1.0, 3.0]];
    let mut vertices = [0.0_f32; VERTEX_FLOATS * VERTEX_COUNT as usize];
    for (index, position) in positions.iter().enumerate() {
        let start = index * VERTEX_FLOATS;
        if let Some(slot) = vertices.get_mut(start..start + 2) {
            slot.copy_from_slice(position);
        }
        if let Some(slot) = vertices.get_mut(start + 2..start + VERTEX_FLOATS) {
            slot.copy_from_slice(&rgba);
        }
    }
    vertices
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::panic)]
mod tests {
    use super::{VERTEX_FLOATS, clip_rect, vertex_data};
    use crate::gdi32::IRect;

    /// A guest rect may sit anywhere, including outside the target: the scissor
    /// must be the intersection, and a fully outside rect must clip to nothing
    /// (never to a negative width, which would be a validation error).
    #[test]
    fn rects_are_clipped_to_the_target() {
        let target = (320, 240);
        let inside = IRect {
            left: 10,
            top: 20,
            right: 40,
            bottom: 60,
        };
        assert_eq!(clip_rect(inside, target.0, target.1), (10, 20, 30, 40));
        let overlapping = IRect {
            left: -5,
            top: 200,
            right: 100,
            bottom: 400,
        };
        assert_eq!(
            clip_rect(overlapping, target.0, target.1),
            (0, 200, 100, 40)
        );
        let outside = IRect {
            left: 400,
            top: 400,
            right: 500,
            bottom: 500,
        };
        // Clamped to the target's far edge with no extent: still a legal
        // scissor, and `fill_rects` skips it because it draws nothing.
        assert_eq!(clip_rect(outside, target.0, target.1), (320, 240, 0, 0));
        let inverted = IRect {
            left: 50,
            top: 50,
            right: 10,
            bottom: 10,
        };
        assert_eq!(clip_rect(inverted, target.0, target.1), (50, 50, 0, 0));
    }

    /// The vertices carry the clear colour as 0RGB channels with an opaque
    /// alpha, at the pipeline's documented stride (position.xy then color.rgba),
    /// so `Bgra8Unorm` stores the same byte the CPU fill wrote.
    #[test]
    fn vertices_carry_the_colour_at_the_pipeline_stride() {
        let vertices = vertex_data(0x00C8_1020);
        assert_eq!(vertices.len(), 3 * VERTEX_FLOATS);
        let expected = [200.0 / 255.0, 16.0 / 255.0, 32.0 / 255.0, 1.0];
        assert_eq!(&vertices[2..6], &expected);
        // The second vertex starts at its own stride offset, with x = 3.
        assert_eq!(vertices[VERTEX_FLOATS], 3.0);
        assert_eq!(&vertices[VERTEX_FLOATS + 2..VERTEX_FLOATS * 2], &expected);
    }
}

#[cfg(test)]
mod compile_tests {
    use super::SolidFill;

    /// The fill pipeline compiles, in both variants, on the process device.
    #[test]
    fn the_fill_pipelines_compile() {
        let Some(device) = crate::gpu::shared_gpu() else {
            return;
        };
        SolidFill::new(
            device.device(),
            safe_metal::texture::PixelFormat::Depth32Float,
        )
        .expect("the colour-fill pipeline pair");
    }
}
