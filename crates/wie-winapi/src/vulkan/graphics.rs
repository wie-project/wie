//! Graphics and compute pipelines.

use std::sync::Arc;

use anyhow::Result;
use naga::ShaderStage;
use safe_metal::compute::ComputePipeline;
use safe_metal::depth_stencil::{CompareFunction, StencilOp};
use safe_metal::pipeline::{
    BlendFactor, BlendOperation, BlendState, ColorAttachment, ColorWriteMask, PrimitiveTopology,
    RenderPipelineDescriptor, RenderPipelineState, VertexAttribute, VertexBufferLayout,
    VertexDescriptor, VertexFormat,
};
use safe_metal::render::{CullMode, FillMode, PrimitiveType, Winding};

use super::format;
use super::pass::{Rect, TargetFormats};
use super::shader::{ShaderModule, Slot, Stage, StageRequest};
use super::{
    Fields, HandlerContext, VK_ERROR_INITIALIZATION_FAILED, VK_ERROR_UNKNOWN, VK_SUCCESS,
    VulkanState, WinApiHandlerResult, arg, bytes_at, finish_result, offset_of, u32_arg, u32_at,
    write_u64,
};
use crate::guest_string::read_ansi_lossy;

/// The descriptors one stage of a pipeline reads.
#[derive(Debug, Default)]
pub(crate) struct StageBindings {
    pub(crate) slots: Vec<Slot>,
    pub(crate) sizes: Vec<(u32, u32)>,
    pub(crate) push_constants: bool,
}

impl From<Stage> for StageBindings {
    fn from(stage: Stage) -> Self {
        Self {
            slots: stage.slots,
            sizes: stage.sizes,
            push_constants: stage.push_constants,
        }
    }
}

/// One `VkPipeline`.
pub(crate) enum Pipeline {
    Graphics(Box<GraphicsPipeline>),
    Compute(Box<ComputeProgram>),
}

pub(crate) struct ComputeProgram {
    pub(crate) state: ComputePipeline,
    pub(crate) bindings: StageBindings,
    pub(crate) workgroup: [u32; 3],
    pub(crate) workgroup_memory: Vec<usize>,
}

pub(crate) struct GraphicsPipeline {
    pub(crate) state: RenderPipelineState,
    pub(crate) vertex: StageBindings,
    pub(crate) fragment: StageBindings,
    /// The Vulkan vertex binding each Metal buffer slot from 0 holds.
    pub(crate) vertex_slots: Vec<u32>,
    pub(crate) primitive: PrimitiveType,
    pub(crate) fixed: FixedState,
}

/// The state that is set on the encoder and not in the Metal pipeline.
#[derive(Debug, Clone, Default)]
pub(crate) struct FixedState {
    pub(crate) cull: CullMode,
    /// `VK_CULL_MODE_FRONT_AND_BACK`: no triangle is drawn.
    pub(crate) cull_all: bool,
    pub(crate) winding: Winding,
    pub(crate) fill: FillMode,
    pub(crate) depth_clamp: bool,
    pub(crate) depth: DepthState,
    /// Constant, clamp, slope; `None` when the pipeline has no bias.
    pub(crate) bias: Option<[f32; 3]>,
    pub(crate) blend_constants: [f32; 4],
    pub(crate) viewport: Option<[f32; 6]>,
    pub(crate) scissor: Option<Rect>,
    pub(crate) dynamic: Dynamic,
}

/// Which parts of [`FixedState`] the command buffer says instead.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Dynamic {
    pub(crate) viewport: bool,
    pub(crate) scissor: bool,
    pub(crate) bias: bool,
    pub(crate) blend_constants: bool,
    pub(crate) compare_mask: bool,
    pub(crate) write_mask: bool,
    pub(crate) reference: bool,
}

/// The stencil state of one face.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub(crate) struct StencilFace {
    pub(crate) fail: StencilOp,
    pub(crate) pass: StencilOp,
    pub(crate) depth_fail: StencilOp,
    pub(crate) compare: CompareFunction,
    pub(crate) compare_mask: u32,
    pub(crate) write_mask: u32,
    pub(crate) reference: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub(crate) struct DepthState {
    pub(crate) compare: CompareFunction,
    pub(crate) write: bool,
    /// The front and back faces, when the stencil test is on.
    pub(crate) stencil: Option<[StencilFace; 2]>,
}

/// Metal's vertex format for a `VkFormat`.
pub(crate) fn vertex_format(format: u32) -> Option<VertexFormat> {
    Some(match format {
        9 => VertexFormat::UChar1Normalized,
        10 => VertexFormat::Char1Normalized,
        13 => VertexFormat::UChar1,
        14 => VertexFormat::Char1,
        16 => VertexFormat::UChar2Normalized,
        17 => VertexFormat::Char2Normalized,
        20 => VertexFormat::UChar2,
        21 => VertexFormat::Char2,
        37 | 51 => VertexFormat::UChar4Normalized,
        38 | 52 => VertexFormat::Char4Normalized,
        41 | 55 => VertexFormat::UChar4,
        42 | 56 => VertexFormat::Char4,
        44 => VertexFormat::UChar4NormalizedBgra,
        64 => VertexFormat::UInt1010102Normalized,
        70 => VertexFormat::UShort1Normalized,
        71 => VertexFormat::Short1Normalized,
        74 => VertexFormat::UShort1,
        75 => VertexFormat::Short1,
        76 => VertexFormat::Half1,
        77 => VertexFormat::UShort2Normalized,
        78 => VertexFormat::Short2Normalized,
        81 => VertexFormat::UShort2,
        82 => VertexFormat::Short2,
        83 => VertexFormat::Half2,
        91 => VertexFormat::UShort4Normalized,
        92 => VertexFormat::Short4Normalized,
        95 => VertexFormat::UShort4,
        96 => VertexFormat::Short4,
        97 => VertexFormat::Half4,
        98 => VertexFormat::UInt1,
        99 => VertexFormat::Int1,
        100 => VertexFormat::Float1,
        101 => VertexFormat::UInt2,
        102 => VertexFormat::Int2,
        103 => VertexFormat::Float2,
        104 => VertexFormat::UInt3,
        105 => VertexFormat::Int3,
        106 => VertexFormat::Float3,
        107 => VertexFormat::UInt4,
        108 => VertexFormat::Int4,
        109 => VertexFormat::Float4,
        _ => return None,
    })
}

/// `VkCompareOp`.
pub(crate) fn compare(op: u32) -> CompareFunction {
    match op {
        0 => CompareFunction::Never,
        1 => CompareFunction::Less,
        2 => CompareFunction::Equal,
        3 => CompareFunction::LessEqual,
        4 => CompareFunction::Greater,
        5 => CompareFunction::NotEqual,
        6 => CompareFunction::GreaterEqual,
        _ => CompareFunction::Always,
    }
}

/// `VkStencilOp`.
fn stencil_op(op: u32) -> StencilOp {
    match op {
        1 => StencilOp::Zero,
        2 => StencilOp::Replace,
        3 => StencilOp::IncrementClamp,
        4 => StencilOp::DecrementClamp,
        5 => StencilOp::Invert,
        6 => StencilOp::IncrementWrap,
        7 => StencilOp::DecrementWrap,
        _ => StencilOp::Keep,
    }
}

/// `VkBlendFactor`.
fn blend_factor(factor: u32) -> BlendFactor {
    match factor {
        1 => BlendFactor::One,
        2 => BlendFactor::SourceColor,
        3 => BlendFactor::OneMinusSourceColor,
        4 => BlendFactor::DestinationColor,
        5 => BlendFactor::OneMinusDestinationColor,
        6 => BlendFactor::SourceAlpha,
        7 => BlendFactor::OneMinusSourceAlpha,
        8 => BlendFactor::DestinationAlpha,
        9 => BlendFactor::OneMinusDestinationAlpha,
        10 => BlendFactor::ConstantColor,
        11 => BlendFactor::OneMinusConstantColor,
        12 => BlendFactor::ConstantAlpha,
        13 => BlendFactor::OneMinusConstantAlpha,
        14 => BlendFactor::SourceAlphaSaturated,
        15 => BlendFactor::Source1Color,
        16 => BlendFactor::OneMinusSource1Color,
        17 => BlendFactor::Source1Alpha,
        18 => BlendFactor::OneMinusSource1Alpha,
        _ => BlendFactor::Zero,
    }
}

/// `VkBlendOp`.
fn blend_op(op: u32) -> BlendOperation {
    match op {
        1 => BlendOperation::Subtract,
        2 => BlendOperation::ReverseSubtract,
        3 => BlendOperation::Min,
        4 => BlendOperation::Max,
        _ => BlendOperation::Add,
    }
}

/// `VkPrimitiveTopology`; `None` for the ones Apple GPUs cannot draw.
fn topology(value: u32) -> Option<(PrimitiveType, PrimitiveTopology)> {
    Some(match value {
        0 => (PrimitiveType::Point, PrimitiveTopology::Point),
        1 => (PrimitiveType::Line, PrimitiveTopology::Line),
        2 => (PrimitiveType::LineStrip, PrimitiveTopology::Line),
        3 => (PrimitiveType::Triangle, PrimitiveTopology::Triangle),
        4 => (PrimitiveType::TriangleStrip, PrimitiveTopology::Triangle),
        _ => return None,
    })
}

/// A shader stage as the guest named it.
struct GuestStage {
    module: Arc<ShaderModule>,
    entry: String,
    constants: naga::back::PipelineConstants,
}

#[derive(Debug, Clone, Copy)]
struct VertexBinding {
    binding: u32,
    stride: u32,
    per_instance: bool,
}

#[derive(Debug, Clone, Copy)]
struct Attribute {
    location: u32,
    binding: u32,
    format: u32,
    offset: u32,
}

/// Everything read from one `VkGraphicsPipelineCreateInfo`, ready to compile
/// without the guest.
struct GraphicsSpec {
    vertex: GuestStage,
    fragment: Option<GuestStage>,
    bindings: Vec<VertexBinding>,
    attributes: Vec<Attribute>,
    topology: u32,
    samples: u32,
    alpha_to_coverage: bool,
    discard: bool,
    blend: Vec<(Option<BlendState>, ColorWriteMask)>,
    formats: TargetFormats,
    fixed: FixedState,
}

impl GraphicsSpec {
    fn build(self) -> Result<GraphicsPipeline, String> {
        let failed = |error: safe_metal::Error| error.to_string();
        let gpu = crate::gpu::shared_gpu().ok_or("no GPU")?;
        let (primitive, class) = topology(self.topology)
            .ok_or_else(|| format!("primitive topology {} is not drawn", self.topology))?;
        let (vertex_slots, vertices) = self.vertex_descriptor()?;
        let vertex = self.vertex.module.translate(&StageRequest {
            stage: ShaderStage::Vertex,
            entry: self.vertex.entry.clone(),
            first_buffer: u32::try_from(vertex_slots.len()).unwrap_or(u32::MAX),
            points: primitive == PrimitiveType::Point,
            constants: self.vertex.constants.clone(),
        })?;
        let fragment = self.fragment.as_ref().filter(|_| !self.discard);
        let fragment = fragment.map(|stage| {
            stage.module.translate(&StageRequest {
                stage: ShaderStage::Fragment,
                entry: stage.entry.clone(),
                first_buffer: 0,
                points: false,
                constants: stage.constants.clone(),
            })
        });
        let fragment = fragment.transpose()?;

        let mut descriptor = RenderPipelineDescriptor::new(vertex.compile()?)
            .with_vertex_descriptor(vertices)
            .with_primitive_topology(class)
            .with_sample_count(self.samples)
            .with_alpha_to_coverage(self.alpha_to_coverage)
            .with_rasterization(!self.discard);
        if let Some(fragment) = &fragment {
            descriptor = descriptor.with_fragment_function(fragment.compile()?);
        }
        // A pass keeps its colour attachments without gaps.
        let colors = self.formats.colors.iter().map_while(|format| *format);
        for (index, format) in colors.enumerate() {
            let mut attachment = ColorAttachment::new(format);
            if let Some((blend, mask)) = self.blend.get(index) {
                attachment = attachment.with_write_mask(*mask);
                if let Some(blend) = blend {
                    attachment = attachment.with_blending(*blend);
                }
            }
            descriptor = descriptor.with_color_attachment(index, attachment);
        }
        if let Some(format) = self.formats.depth_stencil {
            if format.is_depth() {
                descriptor = descriptor.with_depth_format(format);
            }
            if format.has_stencil() {
                descriptor = descriptor.with_stencil_format(format);
            }
        }
        let state = RenderPipelineState::new(gpu.device(), &descriptor).map_err(failed)?;
        crate::gpu::stats::add_pipeline();
        Ok(GraphicsPipeline {
            state,
            vertex: vertex.into(),
            fragment: fragment.map(StageBindings::from).unwrap_or_default(),
            vertex_slots,
            primitive,
            fixed: self.fixed,
        })
    }

    /// The vertex layout, with the bindings in use moved to slots from 0.
    fn vertex_descriptor(&self) -> Result<(Vec<u32>, VertexDescriptor), String> {
        let mut slots: Vec<u32> = Vec::new();
        for attribute in &self.attributes {
            if !slots.contains(&attribute.binding) {
                slots.push(attribute.binding);
            }
        }
        let slot_of = |binding: u32| {
            let index = slots.iter().position(|slot| *slot == binding)?;
            u64::try_from(index).ok()
        };
        let mut attributes: Vec<Option<VertexAttribute>> = Vec::new();
        for attribute in &self.attributes {
            let format = vertex_format(attribute.format)
                .ok_or_else(|| format!("no vertex format for VkFormat {}", attribute.format))?;
            let slot = slot_of(attribute.binding).ok_or("vertex binding")?;
            let location = usize::try_from(attribute.location).unwrap_or(usize::MAX);
            if location > 30 {
                return Err(format!("vertex attribute location {location}"));
            }
            if attributes.len() <= location {
                attributes.resize(location.saturating_add(1), None);
            }
            if let Some(entry) = attributes.get_mut(location) {
                let offset = u64::from(attribute.offset);
                *entry = Some(VertexAttribute::new(format, offset, slot));
            }
        }
        let mut descriptor = VertexDescriptor::new();
        // The index of an attribute is its location. One the pipeline leaves out
        // repeats another, which no shader input reads.
        let filler = attributes.iter().find_map(|attribute| *attribute);
        for attribute in attributes {
            if let Some(attribute) = attribute.or(filler) {
                descriptor = descriptor.with_attribute(attribute);
            }
        }
        for binding in &self.bindings {
            let Some(slot) = slot_of(binding.binding) else {
                continue;
            };
            let stride = u64::from(binding.stride);
            descriptor = descriptor.with_layout(if binding.stride == 0 {
                // Every vertex reads the same element.
                let end = self.attributes.iter().filter_map(|attribute| {
                    let size = vertex_format(attribute.format)?.size();
                    (attribute.binding == binding.binding)
                        .then(|| u64::from(attribute.offset).saturating_add(size))
                });
                let end = end.max().unwrap_or(4).next_multiple_of(4);
                VertexBufferLayout::constant(slot, end)
            } else if binding.per_instance {
                VertexBufferLayout::per_instance(slot, stride, 1)
            } else {
                VertexBufferLayout::new(slot, stride)
            });
        }
        Ok((slots, descriptor))
    }
}

/// Read one `VkPipelineShaderStageCreateInfo`.
fn read_stage(ctx: &mut HandlerContext<'_>, address: u64) -> Result<Option<(u32, GuestStage)>> {
    let info = Fields::<48>::read(ctx.engine, address)?;
    let Some(module) = ctx
        .state
        .vulkan()
        .shader_modules
        .get(&info.u64(24))
        .cloned()
    else {
        return Ok(None);
    };
    let entry = read_ansi_lossy(ctx.engine, info.u64(32), 256)?;
    let mut constants = naga::back::PipelineConstants::default();
    if info.u64(40) != 0 {
        let special = Fields::<32>::read(ctx.engine, info.u64(40))?;
        for index in 0..u64::from(special.u32(0)) {
            let entry = Fields::<16>::read(ctx.engine, offset_of(special.u64(8), index * 16))?;
            let (id, offset, size) = (entry.u32(0), entry.u32(4), entry.u64(8));
            let size = usize::try_from(size.min(8)).unwrap_or(8);
            let data = bytes_at(ctx.engine, special.u64(24), u64::from(offset), size)?;
            if let Some(value) = module.constant(id, &data) {
                constants.insert(id.to_string(), value);
            }
        }
    }
    let stage = GuestStage {
        module,
        entry,
        constants,
    };
    Ok(Some((info.u32(20), stage)))
}

/// Read one `VkStencilOpState`.
fn stencil_face(state: &Fields<104>, base: usize) -> StencilFace {
    StencilFace {
        fail: stencil_op(state.u32(base)),
        pass: stencil_op(state.u32(base + 4)),
        depth_fail: stencil_op(state.u32(base + 8)),
        compare: compare(state.u32(base + 12)),
        compare_mask: state.u32(base + 16),
        write_mask: state.u32(base + 20),
        reference: state.u32(base + 24),
    }
}

/// Read a `VkViewport`: x, y, width, height and the two depths.
pub(super) fn viewport(fields: &Fields<24>) -> [f32; 6] {
    [
        fields.f32(0),
        fields.f32(4),
        fields.f32(8),
        fields.f32(12),
        fields.f32(16),
        fields.f32(20),
    ]
}

fn read_dynamic(ctx: &mut HandlerContext<'_>, address: u64) -> Result<Dynamic> {
    let mut dynamic = Dynamic::default();
    if address != 0 {
        let info = Fields::<32>::read(ctx.engine, address)?;
        for index in 0..u64::from(info.u32(20)) {
            match u32_at(ctx.engine, info.u64(24), index * 4)? {
                0 => dynamic.viewport = true,
                1 => dynamic.scissor = true,
                3 => dynamic.bias = true,
                4 => dynamic.blend_constants = true,
                6 => dynamic.compare_mask = true,
                7 => dynamic.write_mask = true,
                8 => dynamic.reference = true,
                _ => {}
            }
        }
    }
    Ok(dynamic)
}

/// Rasterization, depth and stencil, viewport and blend constants.
fn read_fixed(ctx: &mut HandlerContext<'_>, info: &Fields<144>) -> Result<FixedState> {
    let raster = Fields::<64>::read(ctx.engine, info.u64(64))?;
    let discard = raster.u32(24) != 0;
    let culled = raster.u32(32);
    let mut fixed = FixedState {
        cull: match culled {
            1 => CullMode::Front,
            2 => CullMode::Back,
            _ => CullMode::None,
        },
        cull_all: culled == 3,
        winding: if raster.u32(36) == 0 {
            Winding::CounterClockwise
        } else {
            Winding::Clockwise
        },
        fill: if raster.u32(28) == 1 {
            FillMode::Lines
        } else {
            FillMode::Fill
        },
        depth_clamp: raster.u32(20) != 0,
        bias: (raster.u32(40) != 0).then(|| [raster.f32(44), raster.f32(48), raster.f32(52)]),
        dynamic: read_dynamic(ctx, info.u64(96))?,
        ..FixedState::default()
    };
    // A pipeline that rasterizes nothing leaves the rest undefined.
    if discard {
        return Ok(fixed);
    }
    if info.u64(56) != 0 {
        let state = Fields::<48>::read(ctx.engine, info.u64(56))?;
        if !fixed.dynamic.viewport && state.u64(24) != 0 {
            let fields = Fields::<24>::read(ctx.engine, state.u64(24))?;
            fixed.viewport = Some(viewport(&fields));
        }
        if !fixed.dynamic.scissor && state.u64(40) != 0 {
            fixed.scissor = Some(Fields::<16>::read(ctx.engine, state.u64(40))?.rect(0));
        }
    }
    if info.u64(80) != 0 {
        let state = Fields::<104>::read(ctx.engine, info.u64(80))?;
        if state.u32(20) != 0 {
            fixed.depth.compare = compare(state.u32(28));
            fixed.depth.write = state.u32(24) != 0;
        }
        if state.u32(36) != 0 {
            fixed.depth.stencil = Some([stencil_face(&state, 40), stencil_face(&state, 68)]);
        }
    }
    if info.u64(88) != 0 {
        let state = Fields::<56>::read(ctx.engine, info.u64(88))?;
        fixed.blend_constants = [state.f32(40), state.f32(44), state.f32(48), state.f32(52)];
    }
    Ok(fixed)
}

fn read_blend(
    ctx: &mut HandlerContext<'_>,
    address: u64,
) -> Result<Vec<(Option<BlendState>, ColorWriteMask)>> {
    let mut blend = Vec::new();
    if address == 0 {
        return Ok(blend);
    }
    let info = Fields::<56>::read(ctx.engine, address)?;
    for index in 0..u64::from(info.u32(28)) {
        let entry = Fields::<32>::read(ctx.engine, offset_of(info.u64(32), index * 32))?;
        let state = (entry.u32(0) != 0).then(|| BlendState {
            src_rgb: blend_factor(entry.u32(4)),
            dst_rgb: blend_factor(entry.u32(8)),
            rgb_op: blend_op(entry.u32(12)),
            src_alpha: blend_factor(entry.u32(16)),
            dst_alpha: blend_factor(entry.u32(20)),
            alpha_op: blend_op(entry.u32(24)),
        });
        let mut mask = ColorWriteMask::NONE;
        for (bit, channel) in [
            (1, ColorWriteMask::RED),
            (2, ColorWriteMask::GREEN),
            (4, ColorWriteMask::BLUE),
            (8, ColorWriteMask::ALPHA),
        ] {
            if entry.u32(28) & bit != 0 {
                mask = mask | channel;
            }
        }
        blend.push((state, mask));
    }
    Ok(blend)
}

/// The formats a pipeline draws into: its render pass's, or the ones a
/// `VkPipelineRenderingCreateInfo` lists.
fn read_formats(
    ctx: &mut HandlerContext<'_>,
    address: u64,
    info: &Fields<144>,
) -> Result<TargetFormats> {
    const RENDERING: u32 = 1_000_044_002;
    if let Some(pass) = ctx.state.vulkan().render_passes.get(&info.u64(112)) {
        return Ok(pass.formats(info.u32(120)));
    }
    let Some(rendering) = super::find_in_chain(ctx.engine, address, RENDERING)? else {
        return Ok(TargetFormats::default());
    };
    let rendering = Fields::<40>::read(ctx.engine, rendering)?;
    let pixel = |format| format::lookup(format).map(|format| format.pixel);
    let mut colors = Vec::new();
    for index in 0..u64::from(rendering.u32(20)) {
        colors.push(pixel(u32_at(ctx.engine, rendering.u64(24), index * 4)?));
    }
    Ok(TargetFormats {
        colors,
        depth_stencil: pixel(rendering.u32(32)).or(pixel(rendering.u32(36))),
    })
}

fn read_graphics(ctx: &mut HandlerContext<'_>, address: u64) -> Result<Option<GraphicsSpec>> {
    const VERTEX: u32 = 0x1;
    const FRAGMENT: u32 = 0x10;
    let info = Fields::<144>::read(ctx.engine, address)?;
    let (mut vertex, mut fragment) = (None, None);
    for index in 0..u64::from(info.u32(20)) {
        match read_stage(ctx, offset_of(info.u64(24), index * 48))? {
            Some((VERTEX, stage)) => vertex = Some(stage),
            Some((FRAGMENT, stage)) => fragment = Some(stage),
            _ => {
                tracing::warn!(target: "wiegui", "Vulkan: a pipeline stage is not supported");
                return Ok(None);
            }
        }
    }
    let Some(vertex) = vertex else {
        return Ok(None);
    };
    let (mut bindings, mut attributes) = (Vec::new(), Vec::new());
    if info.u64(32) != 0 {
        let input = Fields::<48>::read(ctx.engine, info.u64(32))?;
        for index in 0..u64::from(input.u32(20)) {
            let entry = Fields::<12>::read(ctx.engine, offset_of(input.u64(24), index * 12))?;
            bindings.push(VertexBinding {
                binding: entry.u32(0),
                stride: entry.u32(4),
                per_instance: entry.u32(8) != 0,
            });
        }
        for index in 0..u64::from(input.u32(32)) {
            let entry = Fields::<16>::read(ctx.engine, offset_of(input.u64(40), index * 16))?;
            attributes.push(Attribute {
                location: entry.u32(0),
                binding: entry.u32(4),
                format: entry.u32(8),
                offset: entry.u32(12),
            });
        }
    }
    let fixed = read_fixed(ctx, &info)?;
    let discard = u32_at(ctx.engine, info.u64(64), 24)? != 0;
    let (mut samples, mut alpha_to_coverage) = (1, false);
    if info.u64(72) != 0 && !discard {
        let multisample = Fields::<48>::read(ctx.engine, info.u64(72))?;
        samples = multisample.u32(20).max(1);
        alpha_to_coverage = multisample.u32(40) != 0;
    }
    Ok(Some(GraphicsSpec {
        vertex,
        fragment,
        bindings,
        attributes,
        topology: u32_at(ctx.engine, info.u64(40), 20)?,
        samples,
        alpha_to_coverage,
        discard,
        blend: if discard {
            Vec::new()
        } else {
            read_blend(ctx, info.u64(88))?
        },
        formats: read_formats(ctx, address, &info)?,
        fixed,
    }))
}

/// Something a pipeline can be compiled from without the guest.
type Compile = Box<dyn FnOnce() -> Result<Pipeline, String>>;

/// The body both `vkCreate*Pipelines` share: read every description, then
/// compile without the lock, because Metal takes milliseconds for each.
fn create_pipelines(
    ctx: &mut HandlerContext<'_>,
    stride: u64,
    read: fn(&mut HandlerContext<'_>, u64) -> Result<Option<Compile>>,
) -> Result<WinApiHandlerResult> {
    let (count, infos) = (u32_arg(ctx, 2)?, arg(ctx.engine, 3)?);
    let out = arg(ctx.engine, 5)?;
    if infos == 0 || out == 0 {
        return finish_result(ctx, VK_ERROR_INITIALIZATION_FAILED);
    }
    let mut waiting = Vec::new();
    for index in 0..u64::from(count) {
        waiting.push(read(ctx, offset_of(infos, index * stride))?);
    }
    ctx.unlocked(
        move |_| {
            let compiled = waiting.into_iter().map(|compile| match compile {
                Some(compile) => compile(),
                None => Err("the description is not supported".to_owned()),
            });
            compiled.collect::<Vec<_>>()
        },
        move |ctx, compiled| {
            let mut code = VK_SUCCESS;
            for (index, pipeline) in (0_u64..).zip(compiled) {
                let state: &mut VulkanState = ctx.state.vulkan();
                let id = match pipeline {
                    Ok(pipeline) => {
                        let id = state.next_id();
                        state.pipelines.insert(id, pipeline);
                        id
                    }
                    Err(error) => {
                        tracing::warn!(target: "wiegui", %error, "Vulkan: no pipeline");
                        code = VK_ERROR_UNKNOWN;
                        0
                    }
                };
                write_u64(ctx.engine, offset_of(out, index * 8), id)?;
            }
            finish_result(ctx, code)
        },
    )
}

/// Handles `vulkan-1.dll!vkCreateGraphicsPipelines`.
pub(crate) fn handle_vk_create_graphics_pipelines(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    create_pipelines(ctx, 144, |ctx, address| {
        let spec = read_graphics(ctx, address)?;
        Ok(spec.map(|spec| -> Compile {
            Box::new(move || Ok(Pipeline::Graphics(Box::new(spec.build()?))))
        }))
    })
}

/// Handles `vulkan-1.dll!vkCreateComputePipelines`.
pub(crate) fn handle_vk_create_compute_pipelines(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    create_pipelines(ctx, 96, |ctx, address| {
        let stage = read_stage(ctx, offset_of(address, 24))?;
        Ok(stage.map(|(_, stage)| -> Compile {
            Box::new(move || Ok(Pipeline::Compute(Box::new(compile_compute(&stage)?))))
        }))
    })
}

fn compile_compute(stage: &GuestStage) -> Result<ComputeProgram, String> {
    let gpu = crate::gpu::shared_gpu().ok_or("no GPU")?;
    let translated = stage.module.translate(&StageRequest {
        stage: ShaderStage::Compute,
        entry: stage.entry.clone(),
        first_buffer: 0,
        points: false,
        constants: stage.constants.clone(),
    })?;
    let state = ComputePipeline::new(gpu.device(), &translated.compile()?)
        .map_err(|error| error.to_string())?;
    Ok(ComputeProgram {
        state,
        workgroup: translated.workgroup,
        workgroup_memory: translated.workgroup_memory.clone(),
        bindings: translated.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::super::command::{BufferImageRegion, Command, CommandBufferObject, Layers};
    use super::super::encode::Encoder;
    use super::super::pass::{LoadOp, PassBegin, Target};
    use super::super::spirv::fixtures;
    use super::super::{VulkanState, format, image, memory};
    use super::*;
    use safe_metal::buffer::{Buffer, StorageMode};
    use safe_metal::texture::{PixelFormat, TextureDescriptor};

    const SIDE: u32 = 8;

    /// Record a draw the way a program does and look at the pixels: the top
    /// left quarter has the colour of the push constants, the rest the clear
    /// colour.
    #[test]
    fn a_draw_colours_the_pixels_it_covers() {
        let Some(gpu) = crate::gpu::shared_gpu() else {
            return;
        };
        let (pipeline, target, view, vertices, pixels, commands) = (1, 2, 3, 4, 5, 6);
        let mut state = VulkanState::default();

        let module = ShaderModule::parse(&fixtures::triangle()).expect("a module");
        let module = Arc::new(module);
        let stage = |entry: &str| GuestStage {
            module: Arc::clone(&module),
            entry: entry.to_owned(),
            constants: naga::back::PipelineConstants::default(),
        };
        let spec = GraphicsSpec {
            vertex: stage("main"),
            fragment: Some(stage("frag")),
            bindings: vec![VertexBinding {
                binding: 0,
                stride: 8,
                per_instance: false,
            }],
            attributes: vec![Attribute {
                location: 0,
                binding: 0,
                format: 103, // VK_FORMAT_R32G32_SFLOAT
                offset: 0,
            }],
            topology: 3, // VK_PRIMITIVE_TOPOLOGY_TRIANGLE_LIST
            samples: 1,
            alpha_to_coverage: false,
            discard: false,
            blend: Vec::new(),
            formats: TargetFormats {
                colors: vec![Some(PixelFormat::Rgba8Unorm)],
                depth_stencil: None,
            },
            fixed: FixedState {
                viewport: Some([0.0, 0.0, SIDE as f32, SIDE as f32, 0.0, 1.0]),
                // Without an attachment to test against, everything passes.
                depth: DepthState {
                    compare: CompareFunction::Never,
                    ..DepthState::default()
                },
                ..FixedState::default()
            },
        };
        let built = spec.build().expect("a pipeline");
        state
            .pipelines
            .insert(pipeline, Pipeline::Graphics(Box::new(built)));

        let rgba = format::lookup(37).expect("VK_FORMAT_R8G8B8A8_UNORM");
        let shape = TextureDescriptor::new(SIDE, SIDE, rgba.pixel);
        let texture = image::create_texture(rgba, &shape, 0, false).expect("a texture");
        let texture = Arc::new(texture);
        state.images.insert(
            target,
            image::ImageObject {
                format: rgba,
                texture: Arc::clone(&texture),
            },
        );
        state.image_views.insert(
            view,
            image::ImageView {
                texture,
                attachment: None,
            },
        );

        // Two triangles over the top left quarter: clip y from -1 is the top.
        let corners: [[f32; 2]; 6] = [
            [-1.0, -1.0],
            [0.0, -1.0],
            [-1.0, 0.0],
            [0.0, -1.0],
            [0.0, 0.0],
            [-1.0, 0.0],
        ];
        let shared = |data: &[u8]| {
            let buffer = Buffer::with_data(gpu.device(), data, StorageMode::Shared);
            Arc::new(buffer.expect("a buffer"))
        };
        let bytes: Vec<u8> = corners
            .iter()
            .flatten()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let read_back = shared(&[0; (SIDE * SIDE * 4) as usize]);
        for (id, buffer) in [(vertices, shared(&bytes)), (pixels, Arc::clone(&read_back))] {
            state.buffers.insert(
                id,
                memory::BufferObject {
                    size: buffer.len() as u64,
                    bound: Some((buffer, 0)),
                },
            );
        }

        let colour: Vec<u8> = [0.0_f32, 1.0, 0.0, 1.0]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let mut red = [0_u8; 16];
        red[..4].copy_from_slice(&1.0_f32.to_le_bytes());
        let whole = Rect {
            x: 0,
            y: 0,
            width: SIDE,
            height: SIDE,
        };
        let mut recorded = CommandBufferObject::default();
        recorded.commands = vec![
            Command::BeginPass(Box::new(PassBegin {
                colors: vec![Some(Target {
                    view,
                    resolve: 0,
                    load: LoadOp::Clear,
                    stencil_load: LoadOp::DontCare,
                    clear: red,
                })],
                depth_stencil: None,
                area: whole,
            })),
            Command::BindPipeline(pipeline),
            Command::PushConstants {
                offset: 0,
                data: colour,
            },
            Command::VertexBuffers {
                first: 0,
                buffers: vec![(vertices, 0)],
            },
            Command::Draw {
                vertices: 6,
                instances: 1,
                first_vertex: 0,
                first_instance: 0,
            },
            Command::EndPass,
            Command::CopyBufferImage {
                buffer: pixels,
                image: target,
                to_image: false,
                regions: vec![BufferImageRegion {
                    offset: 0,
                    row_length: 0,
                    image_height: 0,
                    image: Layers {
                        aspects: 1,
                        mip: 0,
                        layer: 0,
                        layers: 1,
                    },
                    origin: [0; 3],
                    size: [SIDE, SIDE, 1],
                }],
            },
        ];
        state.command_buffers.insert(commands, recorded);

        let metal = gpu.queue().command_buffer().expect("commands");
        let mut encoder = Encoder::new(&state, &metal);
        encoder.run_buffer(commands);
        drop(encoder.finish());
        let committed = metal.commit();
        let _status = committed.wait_until_completed();
        assert!(committed.error().is_none(), "{:?}", committed.error());

        let mut drawn = [0_u8; (SIDE * SIDE * 4) as usize];
        read_back.read_bytes(0, &mut drawn).expect("in range");
        for (index, pixel) in drawn.chunks_exact(4).enumerate() {
            let (x, y) = (index as u32 % SIDE, index as u32 / SIDE);
            let covered = x < SIDE / 2 && y < SIDE / 2;
            let wanted = if covered {
                [0, 255, 0, 255]
            } else {
                [255, 0, 0, 0]
            };
            assert_eq!(pixel, wanted, "pixel ({x}, {y})");
        }
    }
}
