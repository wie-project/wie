//! The colour-fill pipeline: how a rect clear paints into a render target.
//!
//! A whole-target clear needs no geometry (`LoadOp::Clear`), but D3D9's
//! `Clear(count, pRects, …)` also clears an arbitrary rect list, and a render
//! pass's load op covers the whole attachment. Each rect is therefore filled by
//! drawing one full-viewport triangle through the scissor rect, which is the
//! same primitive a fixed-function `glClear`-per-rect and a phase-3 fill want.
//!
//! The colour travels in the vertex data (one 3-vertex write per clear call, not
//! per rect): wgpu push constants need a feature this device does not request,
//! and a per-vertex attribute needs no bind group at all.

use crate::gdi32::IRect;

/// Three vertices of `position.xy` + `color.rgba`, in clip space.
const VERTEX_BYTES: usize = 24;
const VERTEX_COUNT: usize = 3;

/// A fullscreen triangle whose fragment colour is the vertex colour.
///
/// Positions: `(-1,-1)`, `(3,-1)`, `(-1,3)` — the same oversized triangle the
/// presenter's blit uses (the `x` multiplier must be 4.0 with the `idx` formula
/// there; here the three positions are literal, which is clearer for a constant
/// fill).
const FILL_SHADER: &str = r#"
struct VsOut {
    @builtin(position) position: vec4f,
    @location(0) color: vec4f,
};

@vertex
fn vs_main(@location(0) pos: vec2f, @location(1) color: vec4f) -> VsOut {
    var out: VsOut;
    out.position = vec4f(pos, 0.0, 1.0);
    out.color = color;
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4f {
    return in.color;
}
"#;

const ATTRIBUTES: [wgpu::VertexAttribute; 2] =
    wgpu::vertex_attr_array![0 => Float32x2, 1 => Float32x4];

/// The pipeline plus the three-vertex buffer its colour is written through.
pub(crate) struct SolidFill {
    pipeline: wgpu::RenderPipeline,
    vertices: wgpu::Buffer,
}

impl SolidFill {
    /// Compile the pipeline for `format` and allocate the vertex buffer. Device
    /// level: one per process, like the device.
    pub(crate) fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("wie gpu colour-fill shader"),
            source: wgpu::ShaderSource::Wgsl(FILL_SHADER.into()),
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("wie gpu colour-fill layout"),
            bind_group_layouts: &[],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("wie gpu colour-fill pipeline"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: VERTEX_BYTES as u64,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &ATTRIBUTES,
                })],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    // A clear replaces the destination; it does not blend.
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        let vertices = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("wie gpu colour-fill vertices"),
            size: (VERTEX_BYTES * VERTEX_COUNT) as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self { pipeline, vertices }
    }

    /// Fill every rect in `rects` with `color`, clipped to `width`×`height`.
    ///
    /// The pass must be loaded (`LoadOp::Load`) and already bound to the target;
    /// this only adds draws. Rects outside the target are clipped away, and a
    /// rect that clips to nothing is skipped — `set_scissor_rect` is validated
    /// against the attachment size, so an unclipped guest rect would otherwise
    /// be a validation error rather than a no-op.
    pub(crate) fn fill_rects(
        &self,
        queue: &wgpu::Queue,
        pass: &mut wgpu::RenderPass<'_>,
        rects: &[IRect],
        width: u32,
        height: u32,
        color: wgpu::Color,
    ) {
        let Some(vertices) = vertex_data(color) else {
            return;
        };
        queue.write_buffer(&self.vertices, 0, &vertices);
        pass.set_pipeline(&self.pipeline);
        pass.set_vertex_buffer(0, self.vertices.slice(..));
        let (target_w, target_h) = (
            i32::try_from(width).unwrap_or(i32::MAX),
            i32::try_from(height).unwrap_or(i32::MAX),
        );
        for rect in rects {
            let (x, y, w, h) = clip_rect(*rect, target_w, target_h);
            if w == 0 || h == 0 {
                continue;
            }
            pass.set_scissor_rect(x, y, w, h);
            pass.draw(0..VERTEX_COUNT as u32, 0..1);
        }
    }
}

/// `rect` clipped to a `width`×`height` target, as `(x, y, w, h)` suitable for
/// `set_scissor_rect` (an empty rect is returned as zeros).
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
/// `None` for a non-finite channel — a guest could hand us a `D3DCOLOR` whose
/// bytes are always finite, so this is a defence against a future float caller,
/// not a reachable case today.
fn vertex_data(color: wgpu::Color) -> Option<[u8; VERTEX_BYTES * VERTEX_COUNT]> {
    let channels = [
        color.r as f32,
        color.g as f32,
        color.b as f32,
        color.a as f32,
    ];
    if channels.iter().any(|c| !c.is_finite()) {
        return None;
    }
    let positions: [[f32; 2]; VERTEX_COUNT] = [[-1.0, -1.0], [3.0, -1.0], [-1.0, 3.0]];
    let mut bytes = [0_u8; VERTEX_BYTES * VERTEX_COUNT];
    for (index, position) in positions.iter().enumerate() {
        let mut vertex = [0_f32; 6];
        if let Some(slot) = vertex.first_chunk_mut::<2>() {
            *slot = *position;
        }
        if let Some(slot) = vertex.get_mut(2..6) {
            slot.copy_from_slice(&channels);
        }
        for (word, value) in vertex.iter().enumerate() {
            let start = index * VERTEX_BYTES + word * 4;
            if let Some(slot) = bytes.get_mut(start..start + 4) {
                slot.copy_from_slice(&value.to_ne_bytes());
            }
        }
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::{clip_rect, vertex_data};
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
        // scissor (`x + width <= target width`), and `fill_rects` skips it
        // because it draws nothing.
        assert_eq!(clip_rect(outside, target.0, target.1), (320, 240, 0, 0));
        let inverted = IRect {
            left: 50,
            top: 50,
            right: 10,
            bottom: 10,
        };
        assert_eq!(clip_rect(inverted, target.0, target.1), (50, 50, 0, 0));
    }

    /// The vertex buffer carries the clear colour in every vertex, at the
    /// documented stride (position.xy then color.rgba).
    #[test]
    fn vertices_carry_the_colour_at_the_pipeline_stride() {
        let color = wgpu::Color {
            r: 1.0,
            g: 0.5,
            b: 0.25,
            a: 1.0,
        };
        let bytes = vertex_data(color).expect("finite channels");
        assert_eq!(bytes.len(), 3 * 24);
        let first_color = &bytes[8..24];
        let mut words = [0_f32; 4];
        for (word, slot) in words.iter_mut().enumerate() {
            let start = word * 4;
            let raw = &first_color[start..start + 4];
            let mut buf = [0_u8; 4];
            buf.copy_from_slice(raw);
            *slot = f32::from_ne_bytes(buf);
        }
        assert_eq!(words, [1.0, 0.5, 0.25, 1.0]);
        // The second vertex starts at its own stride offset.
        assert_eq!(&bytes[24..28], &3.0_f32.to_ne_bytes()[..]);
    }
}
