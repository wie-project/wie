//! The draws WIE makes itself: clears inside a pass and scaled copies, which
//! Metal has no command for.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use safe_metal::command::CommandBuffer;
use safe_metal::depth_stencil::{DepthStencilDescriptor, DepthStencilState, StencilDescriptor};
use safe_metal::pipeline::{
    ColorAttachment, ColorWriteMask, PrimitiveTopology, RenderPipelineDescriptor,
    RenderPipelineState,
};
use safe_metal::render::{self, PrimitiveType, RenderEncoder};
use safe_metal::sampler::{Filter, SamplerDescriptor, SamplerState};
use safe_metal::texture::{PixelFormat, Texture};

use super::format::{Numeric, numeric};
use super::graphics::{DepthState, StencilFace};
use super::image::{ASPECT_DEPTH, ASPECT_STENCIL};

/// The attachments a pipeline must match.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub(crate) struct TargetLayout {
    pub(crate) colors: Vec<PixelFormat>,
    pub(crate) depth_stencil: Option<PixelFormat>,
    pub(crate) samples: u32,
}

/// What one of the quads writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Paint {
    /// One value into some channels of one colour attachment.
    Color(usize, Numeric, ColorWriteMask),
    /// A depth and a stencil value.
    DepthStencil,
    /// A sampled colour, or a sampled depth.
    Sampled(Numeric),
    SampledDepth,
}

type Cache<K, V> = LazyLock<Mutex<HashMap<K, Arc<V>>>>;
static PIPELINES: Cache<(Paint, TargetLayout), RenderPipelineState> = LazyLock::new(Mutex::default);
/// shortcut: kept for the process, evict once a guest makes them without end.
static DEPTH_STATES: Cache<DepthState, DepthStencilState> = LazyLock::new(Mutex::default);
static SAMPLERS: Cache<bool, SamplerState> = LazyLock::new(Mutex::default);

/// The cached value of `key`, made on its first use.
fn cached<K: Eq + std::hash::Hash, V>(
    cache: &Mutex<HashMap<K, Arc<V>>>,
    key: K,
    make: impl FnOnce(&K) -> Result<V, String>,
) -> Result<Arc<V>, String> {
    let mut cache = cache.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(value) = cache.get(&key) {
        return Ok(Arc::clone(value));
    }
    let value = Arc::new(make(&key)?);
    cache.insert(key, Arc::clone(&value));
    Ok(value)
}

/// The Metal state for a depth and stencil test. The references are not part of
/// it: they are set on the encoder.
pub(crate) fn depth_state(mut wanted: DepthState) -> Result<Arc<DepthStencilState>, String> {
    if let Some(faces) = &mut wanted.stencil {
        for face in faces {
            face.reference = 0;
        }
    }
    cached(&DEPTH_STATES, wanted, |state| {
        let face = |face: StencilFace| StencilDescriptor {
            compare: face.compare,
            stencil_fail: face.fail,
            depth_fail: face.depth_fail,
            depth_stencil_pass: face.pass,
            read_mask: face.compare_mask,
            write_mask: face.write_mask,
        };
        let mut descriptor = DepthStencilDescriptor::new()
            .with_depth_compare(state.compare)
            .with_depth_write(state.write);
        if let Some([front, back]) = state.stencil {
            descriptor = descriptor
                .with_front_stencil(face(front))
                .with_back_stencil(face(back));
        }
        let gpu = crate::gpu::shared_gpu().ok_or("no GPU")?;
        DepthStencilState::new(gpu.device(), &descriptor).map_err(|error| error.to_string())
    })
}

/// A quad over the whole viewport. `depth` is what it writes there.
const VERTEX: &str = "#include <metal_stdlib>
using namespace metal;
struct Quad { float4 uv; float depth; };
struct Corner { float4 position [[position]]; float2 uv; };
vertex Corner quad_vertex(uint id [[vertex_id]], constant Quad& quad [[buffer(0)]]) {
    float2 at = float2(id & 1, id >> 1);
    Corner corner;
    corner.position = float4(at.x * 2.0 - 1.0, 1.0 - at.y * 2.0, quad.depth, 1.0);
    corner.uv = mix(quad.uv.xy, quad.uv.zw, at);
    return corner;
}
";

fn scalar(numeric: Numeric) -> &'static str {
    match numeric {
        Numeric::Float => "float",
        Numeric::Unsigned => "uint",
        Numeric::Signed => "int",
    }
}

fn fragment_source(paint: Paint) -> Option<String> {
    let (output, input, value) = match paint {
        Paint::DepthStencil => return None,
        Paint::Color(index, numeric, _) => {
            let scalar = scalar(numeric);
            (
                format!("{scalar}4 value [[color({index})]]"),
                format!("constant {scalar}4& value [[buffer(0)]]"),
                "value",
            )
        }
        Paint::Sampled(numeric) => {
            let scalar = scalar(numeric);
            (
                format!("{scalar}4 value [[color(0)]]"),
                format!("texture2d<{scalar}> source [[texture(0)]], sampler taken [[sampler(0)]]"),
                "source.sample(taken, corner.uv)",
            )
        }
        Paint::SampledDepth => (
            "float value [[depth(any)]]".to_owned(),
            "depth2d<float> source [[texture(0)]], sampler taken [[sampler(0)]]".to_owned(),
            "source.sample(taken, corner.uv)",
        ),
    };
    Some(format!(
        "{VERTEX}struct Output {{ {output}; }};
fragment Output quad_fragment(Corner corner [[stage_in]], {input}) {{
    Output output;
    output.value = {value};
    return output;
}}
"
    ))
}

fn pipeline(paint: Paint, layout: &TargetLayout) -> Result<Arc<RenderPipelineState>, String> {
    cached(&PIPELINES, (paint, layout.clone()), |(paint, layout)| {
        let failed = |error: safe_metal::Error| error.to_string();
        let gpu = crate::gpu::shared_gpu().ok_or("no GPU")?;
        let fragment = fragment_source(*paint);
        let library = crate::gpu::libraries::library(fragment.as_deref().unwrap_or(VERTEX))?;
        let written = match paint {
            Paint::Color(index, _, mask) => Some((*index, *mask)),
            Paint::Sampled(_) => Some((0, ColorWriteMask::ALL)),
            Paint::DepthStencil | Paint::SampledDepth => None,
        };
        let mut descriptor =
            RenderPipelineDescriptor::new(library.function("quad_vertex").map_err(failed)?)
                .with_primitive_topology(PrimitiveTopology::Triangle)
                .with_sample_count(layout.samples);
        if fragment.is_some() {
            let function = library.function("quad_fragment").map_err(failed)?;
            descriptor = descriptor.with_fragment_function(function);
        }
        for (index, format) in layout.colors.iter().enumerate() {
            let mask = written.filter(|(target, _)| *target == index);
            let mask = mask.map_or(ColorWriteMask::NONE, |(_, mask)| mask);
            let attachment = ColorAttachment::new(*format).with_write_mask(mask);
            descriptor = descriptor.with_color_attachment(index, attachment);
        }
        if let Some(format) = layout.depth_stencil {
            if format.is_depth() {
                descriptor = descriptor.with_depth_format(format);
            }
            if format.has_stencil() {
                descriptor = descriptor.with_stencil_format(format);
            }
        }
        RenderPipelineState::new(gpu.device(), &descriptor).map_err(failed)
    })
}

fn draw_quad(encoder: &mut RenderEncoder<'_>, uv: [f32; 4], depth: f32) -> safe_metal::Result<()> {
    // `float4, float` padded to 32 bytes.
    let quad = [uv[0], uv[1], uv[2], uv[3], depth, 0.0, 0.0, 0.0];
    encoder.set_vertex_bytes(0, &quad)?;
    encoder.set_cull_mode(render::CullMode::None)?;
    encoder.set_triangle_fill_mode(render::FillMode::Fill)?;
    encoder.draw_primitives(PrimitiveType::TriangleStrip, 0, 4, 1, 0)
}

/// Fill the viewport of one colour attachment with a `VkClearColorValue`.
pub(crate) fn clear_color(
    encoder: &mut RenderEncoder<'_>,
    layout: &TargetLayout,
    index: usize,
    value: &[u8; 16],
    mask: ColorWriteMask,
) -> Result<(), String> {
    let failed = |error: safe_metal::Error| error.to_string();
    let Some(format) = layout.colors.get(index) else {
        return Ok(());
    };
    let pipeline = pipeline(Paint::Color(index, numeric(*format), mask), layout)?;
    encoder.set_pipeline(&pipeline).map_err(failed)?;
    encoder
        .set_depth_stencil_state(&*depth_state(DepthState::default())?)
        .map_err(failed)?;
    encoder.set_fragment_bytes(0, value).map_err(failed)?;
    draw_quad(encoder, [0.0; 4], 0.0).map_err(failed)
}

/// Fill the viewport of the depth-stencil attachment with a
/// `VkClearDepthStencilValue`, in the planes `aspects` names.
pub(crate) fn clear_depth_stencil(
    encoder: &mut RenderEncoder<'_>,
    layout: &TargetLayout,
    aspects: u32,
    depth: f32,
    stencil: u32,
    stencil_mask: u32,
) -> Result<(), String> {
    let failed = |error: safe_metal::Error| error.to_string();
    if layout.depth_stencil.is_none() {
        return Ok(());
    }
    let pipeline = pipeline(Paint::DepthStencil, layout)?;
    let face = StencilFace {
        pass: safe_metal::depth_stencil::StencilOp::Replace,
        compare_mask: 0xFF,
        write_mask: stencil_mask,
        ..StencilFace::default()
    };
    let state = depth_state(DepthState {
        write: aspects & ASPECT_DEPTH != 0,
        stencil: (aspects & ASPECT_STENCIL != 0).then_some([face; 2]),
        ..DepthState::default()
    })?;
    encoder.set_pipeline(&pipeline).map_err(failed)?;
    encoder.set_depth_stencil_state(&state).map_err(failed)?;
    encoder
        .set_stencil_reference(stencil, stencil)
        .map_err(failed)?;
    draw_quad(encoder, [0.0; 4], depth.clamp(0.0, 1.0)).map_err(failed)
}

/// Where a scaled copy reads and writes, in texels. The corners of `dst` are in
/// order; those of `src` are not when the picture is flipped.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Stretch {
    pub(crate) src: [[f32; 2]; 2],
    pub(crate) dst: [[f32; 2]; 2],
}

/// Draw `src` scaled into `dst`, both a single level and layer.
pub(crate) fn stretch(
    commands: &CommandBuffer,
    src: &Texture,
    dst: &Texture,
    linear: bool,
    boxes: &Stretch,
) -> Result<(), String> {
    let failed = |error: safe_metal::Error| error.to_string();
    let depth = dst.pixel_format().is_depth();
    let mut pass = render::RenderPassDescriptor::new();
    let layout = if depth {
        pass.set_depth(render::DepthAttachment::new(dst));
        if dst.pixel_format().has_stencil() {
            pass.set_stencil(render::StencilAttachment::new(dst));
        }
        TargetLayout {
            colors: Vec::new(),
            depth_stencil: Some(dst.pixel_format()),
            samples: 1,
        }
    } else {
        pass.push_color(render::ColorAttachment::new(dst))
            .map_err(failed)?;
        TargetLayout {
            colors: vec![dst.pixel_format()],
            depth_stencil: None,
            samples: 1,
        }
    };
    let paint = if depth {
        Paint::SampledDepth
    } else {
        Paint::Sampled(numeric(src.pixel_format()))
    };
    let pipeline = pipeline(paint, &layout)?;
    let sampler = cached(&SAMPLERS, linear, |linear| {
        let filter = if *linear {
            Filter::Linear
        } else {
            Filter::Nearest
        };
        let gpu = crate::gpu::shared_gpu().ok_or("no GPU")?;
        let descriptor = SamplerDescriptor::default()
            .with_min_filter(filter)
            .with_mag_filter(filter);
        SamplerState::new(gpu.device(), &descriptor).map_err(failed)
    })?;
    let state = depth_state(DepthState {
        write: depth,
        ..DepthState::default()
    })?;
    let size = |value: u32| u16::try_from(value).map_or(f32::MAX, f32::from);
    let (width, height) = (size(src.width()), size(src.height()));
    let [[left, top], [right, bottom]] = boxes.src;
    let uv = [left / width, top / height, right / width, bottom / height];
    let [[x0, y0], [x1, y1]] = boxes.dst.map(|corner| corner.map(f64::from));

    let mut encoder = render::begin(commands, &pass).map_err(failed)?;
    encoder.set_pipeline(&pipeline).map_err(failed)?;
    encoder.set_depth_stencil_state(&state).map_err(failed)?;
    encoder.set_fragment_texture(0, src).map_err(failed)?;
    encoder.set_fragment_sampler(0, &sampler).map_err(failed)?;
    encoder
        .set_viewport(x0, y0, x1 - x0, y1 - y0, 0.0, 1.0)
        .map_err(failed)?;
    draw_quad(&mut encoder, uv, 0.0).map_err(failed)?;
    encoder.end();
    Ok(())
}
