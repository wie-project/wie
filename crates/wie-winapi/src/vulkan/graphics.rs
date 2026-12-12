//! Graphics pipelines: SPIR-V in, a Metal render pipeline out.
//!
//! # What a graphics pipeline is here
//!
//! `vkCreateGraphicsPipelines` reads the guest's `VkGraphicsPipelineCreateInfo`
//! into a [`GraphicsSpec`] — a plain record of what was asked for, with no
//! Metal types, so it can be read on a host without a GPU — and, when the host
//! has a device, builds from it:
//!
//! - a [`safe_metal::pipeline::RenderPipelineState`], from the vertex and
//!   fragment entry points of the stages' SPIR-V modules, the vertex fetch
//!   description, the attachment formats and the blend state;
//! - a [`safe_metal::depth_stencil::DepthStencilState`], from the depth and
//!   stencil tests.
//!
//! The state Metal takes per draw rather than per pipeline — cull mode,
//! winding, fill mode, depth bias, blend colour, stencil reference — is kept in
//! [`GraphicsPipeline`] and applied when the pipeline is bound.
//!
//! # Vertex buffers and descriptor buffers share Metal's buffer slots
//!
//! Metal has one flat `buffer(n)` namespace per shader stage, and a vertex
//! fetch and a uniform block both live in it. [`super::shader`] therefore
//! starts a graphics module's descriptor buffer slots at
//! [`super::shader::VERTEX_BUFFER_SLOTS`], and vertex binding `b` is fetched
//! from slot `b`. Without that reservation a vertex shader reading a uniform
//! block at `(set 0, binding 0)` would fetch it as vertex data.
//!
//! # A pipeline that exists but does not draw
//!
//! A stage Metal cannot build, a topology it cannot assemble (a triangle fan),
//! a vertex format it has no fetch for: none of them fail
//! `vkCreateGraphicsPipelines` outright. The object is created with no Metal
//! pipeline and the draws that would use it are skipped, which is the same
//! answer [`crate::d3d12`] gives and for the same reason — a guest with a
//! working fallback path never gets to take it if creation fails.

use anyhow::Result;

use super::command::{ClearValue, DrawMode, DrawState, PassTarget, Recorded, Scissor, Viewport};
use super::memory::pixel_format;
use super::pipeline::{PipelineKind, PipelineObject};
use super::{HandlerContext, u32_at, u64_at};

/// `VK_STRUCTURE_TYPE_PIPELINE_RENDERING_CREATE_INFO`.
const STRUCTURE_TYPE_PIPELINE_RENDERING_CREATE_INFO: u32 = 1_000_044_000;

/// `VK_DYNAMIC_STATE_VIEWPORT`.
const DYNAMIC_VIEWPORT: u32 = 1;
/// `VK_DYNAMIC_STATE_SCISSOR`.
const DYNAMIC_SCISSOR: u32 = 2;
/// `VK_DYNAMIC_STATE_VIEWPORT_WITH_COUNT`.
const DYNAMIC_VIEWPORT_WITH_COUNT: u32 = 1_000_223_000;
/// `VK_DYNAMIC_STATE_SCISSOR_WITH_COUNT`.
const DYNAMIC_SCISSOR_WITH_COUNT: u32 = 1_000_223_001;

// ── The record of a create info ────────────────────────────────────────────

/// One `VkPipelineShaderStageCreateInfo`, flattened.
#[derive(Debug, Clone)]
pub(crate) struct StageSpec {
    /// The `VkShaderModule`.
    pub(crate) module: u64,
    /// `pName`; empty means the module's only entry point.
    pub(crate) entry: String,
}

/// One `VkVertexInputBindingDescription`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BindingSpec {
    /// The binding number, which is also the Metal buffer slot.
    pub(crate) binding: u32,
    /// Bytes between consecutive vertices.
    pub(crate) stride: u32,
    /// `VkVertexInputRate`: 0 per vertex, 1 per instance.
    pub(crate) input_rate: u32,
}

/// One `VkVertexInputAttributeDescription`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct AttributeSpec {
    /// The shader's `Location`, which is also Metal's attribute index.
    pub(crate) location: u32,
    /// The binding it is fetched from.
    pub(crate) binding: u32,
    /// `VkFormat`.
    pub(crate) format: u32,
    /// Byte offset inside the vertex.
    pub(crate) offset: u32,
}

/// One facing of the stencil test.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct StencilFace {
    /// `failOp`.
    pub(crate) fail: u32,
    /// `passOp`.
    pub(crate) pass: u32,
    /// `depthFailOp`.
    pub(crate) depth_fail: u32,
    /// `compareOp`.
    pub(crate) compare: u32,
    /// `compareMask`.
    pub(crate) compare_mask: u32,
    /// `writeMask`.
    pub(crate) write_mask: u32,
    /// `reference`.
    pub(crate) reference: u32,
}

/// The depth and stencil half of a create info.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DepthSpec {
    /// `depthTestEnable`.
    pub(crate) test: bool,
    /// `depthWriteEnable`.
    pub(crate) write: bool,
    /// `depthCompareOp`.
    pub(crate) compare: u32,
    /// `stencilTestEnable`.
    pub(crate) stencil_test: bool,
    /// The front-facing stencil test.
    pub(crate) front: StencilFace,
    /// The back-facing stencil test.
    pub(crate) back: StencilFace,
}

/// One `VkPipelineColorBlendAttachmentState`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct BlendAttachment {
    /// Which colour attachment it configures.
    pub(crate) index: u32,
    /// `blendEnable`.
    pub(crate) blend: bool,
    /// `srcColorBlendFactor`.
    pub(crate) src_color: u32,
    /// `dstColorBlendFactor`.
    pub(crate) dst_color: u32,
    /// `colorBlendOp`.
    pub(crate) color_op: u32,
    /// `srcAlphaBlendFactor`.
    pub(crate) src_alpha: u32,
    /// `dstAlphaBlendFactor`.
    pub(crate) dst_alpha: u32,
    /// `alphaBlendOp`.
    pub(crate) alpha_op: u32,
    /// `colorWriteMask`.
    pub(crate) write_mask: u32,
}

/// Everything one `VkGraphicsPipelineCreateInfo` asks for.
#[derive(Debug, Clone)]
pub(crate) struct GraphicsSpec {
    /// The vertex stage, when the guest declared one.
    pub(crate) vertex: Option<StageSpec>,
    /// The fragment stage, when the guest declared one.
    pub(crate) fragment: Option<StageSpec>,
    /// The vertex buffer bindings.
    pub(crate) bindings: Vec<BindingSpec>,
    /// The vertex attributes.
    pub(crate) attributes: Vec<AttributeSpec>,
    /// `VkPrimitiveTopology`.
    pub(crate) topology: u32,
    /// `primitiveRestartEnable`.
    pub(crate) primitive_restart: bool,
    /// `VkCullModeFlagBits`.
    pub(crate) cull_mode: u32,
    /// `VkFrontFace`.
    pub(crate) front_face: u32,
    /// `VkPolygonMode`.
    pub(crate) polygon_mode: u32,
    /// `rasterizerDiscardEnable`.
    pub(crate) discard: bool,
    /// `depthBiasEnable`, as `(constant factor, slope factor, clamp)`.
    pub(crate) depth_bias: Option<(f32, f32, f32)>,
    /// `rasterizationSamples`.
    pub(crate) sample_count: u32,
    /// `alphaToCoverageEnable`.
    pub(crate) alpha_to_coverage: bool,
    /// The depth/stencil tests, when the guest declared them.
    pub(crate) depth: Option<DepthSpec>,
    /// The blend state per attachment.
    pub(crate) color_attachment_count: u32,
    /// The per-attachment blend states the guest declared.
    pub(crate) blend_attachments: Vec<BlendAttachment>,
    /// `blendConstants`.
    pub(crate) blend_constants: [f32; 4],
    /// `pDynamicStates`, as `VkDynamicState` values.
    pub(crate) dynamic_states: Vec<u32>,
    /// The pipeline's own viewport, when it declares one and the guest does not
    /// drive it dynamically.
    pub(crate) viewport: Option<Viewport>,
    /// The pipeline's own scissor, on the same terms.
    pub(crate) scissor: Option<Scissor>,
    /// The `VkPipelineLayout`.
    pub(crate) layout: u64,
    /// The `VkRenderPass`, or `0` for dynamic rendering.
    pub(crate) render_pass: u64,
    /// The subpass index.
    pub(crate) subpass: u32,
    /// Colour attachment formats, resolved from the render pass or the
    /// dynamic-rendering create info.
    pub(crate) color_formats: Vec<u32>,
    /// The depth attachment format, when the pass has one.
    pub(crate) depth_format: Option<u32>,
}

impl Default for GraphicsSpec {
    fn default() -> Self {
        Self {
            vertex: None,
            fragment: None,
            bindings: Vec::new(),
            attributes: Vec::new(),
            topology: 3,
            primitive_restart: false,
            cull_mode: 0,
            front_face: 1,
            polygon_mode: 0,
            discard: false,
            depth_bias: None,
            sample_count: 1,
            alpha_to_coverage: false,
            depth: None,
            color_attachment_count: 0,
            blend_attachments: Vec::new(),
            blend_constants: [0.0; 4],
            dynamic_states: Vec::new(),
            viewport: None,
            scissor: None,
            layout: 0,
            render_pass: 0,
            subpass: 0,
            color_formats: Vec::new(),
            depth_format: None,
        }
    }
}

impl GraphicsSpec {
    /// Whether the guest drives the viewport itself.
    pub(crate) fn dynamic_viewport(&self) -> bool {
        self.dynamic_states
            .iter()
            .any(|state| matches!(*state, DYNAMIC_VIEWPORT | DYNAMIC_VIEWPORT_WITH_COUNT))
    }

    /// Whether the guest drives the scissor itself.
    pub(crate) fn dynamic_scissor(&self) -> bool {
        self.dynamic_states
            .iter()
            .any(|state| matches!(*state, DYNAMIC_SCISSOR | DYNAMIC_SCISSOR_WITH_COUNT))
    }
}

/// Read one `VkGraphicsPipelineCreateInfo`.
///
/// `Ok(None)` is a structurally impossible description — no stage, or no stage
/// list — which the caller turns into `VK_ERROR_INITIALIZATION_FAILED`; `Err`
/// is a guest-memory read that failed.
pub(crate) fn read_spec(ctx: &mut HandlerContext<'_>, base: u64) -> Result<Option<GraphicsSpec>> {
    // `VkGraphicsPipelineCreateInfo`: sType(0) pNext(8) flags(16)
    // stageCount(20) pStages(24) pVertexInputState(32) pInputAssemblyState(40)
    // pTessellationState(48) pViewportState(56) pRasterizationState(64)
    // pMultisampleState(72) pDepthStencilState(80) pColorBlendState(88)
    // pDynamicState(96) layout(104) renderPass(112) subpass(120)
    // basePipelineHandle(128) basePipelineIndex(136).
    let stage_count = u32_at(ctx.engine, base, 20)?;
    let stages = u64_at(ctx.engine, base, 24)?;
    if stage_count == 0 || stages == 0 {
        return Ok(None);
    }

    let mut spec = GraphicsSpec {
        layout: u64_at(ctx.engine, base, 104)?,
        render_pass: u64_at(ctx.engine, base, 112)?,
        subpass: u32_at(ctx.engine, base, 120)?,
        ..GraphicsSpec::default()
    };

    for index in 0..stage_count.min(8) {
        // `VkPipelineShaderStageCreateInfo`: sType(0) pNext(8) flags(16)
        // stage(20) module(24) pName(32) pSpecializationInfo(40), stride 48.
        let at = stages.wrapping_add(u64::from(index).saturating_mul(48));
        let stage = u32_at(ctx.engine, at, 20)?;
        let module = u64_at(ctx.engine, at, 24)?;
        let name_va = u64_at(ctx.engine, at, 32)?;
        let entry = if name_va == 0 {
            String::new()
        } else {
            crate::guest_string::read_ansi_lossy(ctx.engine, name_va, 128)?
        };
        let record = StageSpec { module, entry };
        match stage {
            1 => spec.vertex = Some(record),
            16 => spec.fragment = Some(record),
            // Tessellation and geometry stages have no Metal equivalent, so
            // the pipeline keeps no stage for them and a draw that needs one
            // is skipped.
            _ => {}
        }
    }

    // `VkPipelineVertexInputStateCreateInfo`: sType(0) pNext(8) flags(16)
    // vertexBindingDescriptionCount(20) pVertexBindingDescriptions(24)
    // vertexAttributeDescriptionCount(32) pVertexAttributeDescriptions(40).
    let vertex_input = u64_at(ctx.engine, base, 32)?;
    if vertex_input != 0 {
        let binding_count = u32_at(ctx.engine, vertex_input, 20)?;
        let bindings_va = u64_at(ctx.engine, vertex_input, 24)?;
        for index in 0..binding_count.min(32) {
            // `VkVertexInputBindingDescription`: binding(0) stride(4)
            // inputRate(8), stride 12.
            let record = bindings_va.wrapping_add(u64::from(index).saturating_mul(12));
            if bindings_va == 0 {
                break;
            }
            spec.bindings.push(BindingSpec {
                binding: u32_at(ctx.engine, record, 0)?,
                stride: u32_at(ctx.engine, record, 4)?,
                input_rate: u32_at(ctx.engine, record, 8)?,
            });
        }
        let attribute_count = u32_at(ctx.engine, vertex_input, 32)?;
        let attributes_va = u64_at(ctx.engine, vertex_input, 40)?;
        for index in 0..attribute_count.min(32) {
            // `VkVertexInputAttributeDescription`: location(0) binding(4)
            // format(8) offset(12), stride 16.
            let record = attributes_va.wrapping_add(u64::from(index).saturating_mul(16));
            if attributes_va == 0 {
                break;
            }
            spec.attributes.push(AttributeSpec {
                location: u32_at(ctx.engine, record, 0)?,
                binding: u32_at(ctx.engine, record, 4)?,
                format: u32_at(ctx.engine, record, 8)?,
                offset: u32_at(ctx.engine, record, 12)?,
            });
        }
    }

    // `VkPipelineInputAssemblyStateCreateInfo`: sType(0) pNext(8) flags(16)
    // topology(20) primitiveRestartEnable(24).
    let input_assembly = u64_at(ctx.engine, base, 40)?;
    if input_assembly != 0 {
        spec.topology = u32_at(ctx.engine, input_assembly, 20)?;
        spec.primitive_restart = u32_at(ctx.engine, input_assembly, 24)? != 0;
    }

    // `VkPipelineRasterizationStateCreateInfo`: sType(0) pNext(8) flags(16)
    // depthClampEnable(20) rasterizerDiscardEnable(24) polygonMode(28)
    // cullMode(32) frontFace(36) depthBiasEnable(40)
    // depthBiasConstantFactor(44) depthBiasClamp(48) depthBiasSlopeFactor(52)
    // lineWidth(56).
    let raster = u64_at(ctx.engine, base, 64)?;
    if raster != 0 {
        spec.discard = u32_at(ctx.engine, raster, 24)? != 0;
        spec.polygon_mode = u32_at(ctx.engine, raster, 28)?;
        spec.cull_mode = u32_at(ctx.engine, raster, 32)?;
        spec.front_face = u32_at(ctx.engine, raster, 36)?;
        if u32_at(ctx.engine, raster, 40)? != 0 {
            let constant = f32_at(ctx, raster, 44)?;
            let clamp = f32_at(ctx, raster, 48)?;
            let slope = f32_at(ctx, raster, 52)?;
            spec.depth_bias = Some((constant, slope, clamp));
        }
    }

    // `VkPipelineMultisampleStateCreateInfo`: sType(0) pNext(8) flags(16)
    // rasterizationSamples(20) … alphaToCoverageEnable(40).
    let multisample = u64_at(ctx.engine, base, 72)?;
    if multisample != 0 {
        spec.sample_count = u32_at(ctx.engine, multisample, 20)?.max(1);
        spec.alpha_to_coverage = u32_at(ctx.engine, multisample, 40)? != 0;
    }

    // `VkPipelineDepthStencilStateCreateInfo`: sType(0) pNext(8) flags(16)
    // depthTestEnable(20) depthWriteEnable(24) depthCompareOp(28)
    // depthBoundsTestEnable(32) stencilTestEnable(36) front(40) back(68)
    // minDepthBounds(96) maxDepthBounds(100).
    let depth_stencil = u64_at(ctx.engine, base, 80)?;
    if depth_stencil != 0 {
        spec.depth = Some(DepthSpec {
            test: u32_at(ctx.engine, depth_stencil, 20)? != 0,
            write: u32_at(ctx.engine, depth_stencil, 24)? != 0,
            compare: u32_at(ctx.engine, depth_stencil, 28)?,
            stencil_test: u32_at(ctx.engine, depth_stencil, 36)? != 0,
            front: read_stencil_face(ctx, depth_stencil, 40)?,
            back: read_stencil_face(ctx, depth_stencil, 68)?,
        });
    }

    // `VkPipelineColorBlendStateCreateInfo`: sType(0) pNext(8) flags(16)
    // logicOpEnable(20) logicOp(24) attachmentCount(28) pAttachments(32)
    // blendConstants(40).
    let blend = u64_at(ctx.engine, base, 88)?;
    if blend != 0 {
        spec.color_attachment_count = u32_at(ctx.engine, blend, 28)?;
        let attachments = u64_at(ctx.engine, blend, 32)?;
        for index in 0..spec.color_attachment_count.min(8) {
            if attachments == 0 {
                break;
            }
            // `VkPipelineColorBlendAttachmentState`: blendEnable(0)
            // srcColorBlendFactor(4) dstColorBlendFactor(8) colorBlendOp(12)
            // srcAlphaBlendFactor(16) dstAlphaBlendFactor(20)
            // alphaBlendOp(24) colorWriteMask(28), stride 32.
            let record = attachments.wrapping_add(u64::from(index).saturating_mul(32));
            spec.blend_attachments.push(BlendAttachment {
                index,
                blend: u32_at(ctx.engine, record, 0)? != 0,
                src_color: u32_at(ctx.engine, record, 4)?,
                dst_color: u32_at(ctx.engine, record, 8)?,
                color_op: u32_at(ctx.engine, record, 12)?,
                src_alpha: u32_at(ctx.engine, record, 16)?,
                dst_alpha: u32_at(ctx.engine, record, 20)?,
                alpha_op: u32_at(ctx.engine, record, 24)?,
                write_mask: u32_at(ctx.engine, record, 28)?,
            });
        }
        for (index, slot) in spec.blend_constants.iter_mut().enumerate() {
            let offset = 40_u64.saturating_add(u64::try_from(index).unwrap_or(0).saturating_mul(4));
            *slot = f32_at(ctx, blend, offset)?;
        }
    }

    // `VkPipelineViewportStateCreateInfo`: sType(0) pNext(8) flags(16)
    // viewportCount(20) pViewports(24) scissorCount(28) pScissors(32).
    let viewport_state = u64_at(ctx.engine, base, 56)?;
    if viewport_state != 0 {
        let viewports = u64_at(ctx.engine, viewport_state, 24)?;
        if u32_at(ctx.engine, viewport_state, 20)? != 0 && viewports != 0 {
            spec.viewport = Some(Viewport {
                x: f32_at(ctx, viewports, 0)?,
                y: f32_at(ctx, viewports, 4)?,
                width: f32_at(ctx, viewports, 8)?,
                height: f32_at(ctx, viewports, 12)?,
                min_depth: f32_at(ctx, viewports, 16)?,
                max_depth: f32_at(ctx, viewports, 20)?,
            });
        }
        let scissors = u64_at(ctx.engine, viewport_state, 32)?;
        if u32_at(ctx.engine, viewport_state, 28)? != 0 && scissors != 0 {
            let (x, y, width, height) = read_rect(ctx, scissors, 0)?;
            spec.scissor = Some(Scissor {
                x,
                y,
                width,
                height,
            });
        }
    }

    // `VkPipelineDynamicStateCreateInfo`: sType(0) pNext(8) flags(16)
    // dynamicStateCount(20) pDynamicStates(24).
    let dynamic = u64_at(ctx.engine, base, 96)?;
    if dynamic != 0 {
        let count = u32_at(ctx.engine, dynamic, 20)?;
        let states = u64_at(ctx.engine, dynamic, 24)?;
        for index in 0..count.min(32) {
            if states == 0 {
                break;
            }
            spec.dynamic_states.push(u32_at(
                ctx.engine,
                states,
                u64::from(index).saturating_mul(4),
            )?);
        }
    }

    Ok(Some(spec))
}

/// One `VkStencilOpState` (`failOp(0) passOp(4) depthFailOp(8) compareOp(12)
/// compareMask(16) writeMask(20) reference(24)`) at `base + offset`.
fn read_stencil_face(ctx: &mut HandlerContext<'_>, base: u64, offset: u64) -> Result<StencilFace> {
    let at = base.wrapping_add(offset);
    Ok(StencilFace {
        fail: u32_at(ctx.engine, at, 0)?,
        pass: u32_at(ctx.engine, at, 4)?,
        depth_fail: u32_at(ctx.engine, at, 8)?,
        compare: u32_at(ctx.engine, at, 12)?,
        compare_mask: u32_at(ctx.engine, at, 16)?,
        write_mask: u32_at(ctx.engine, at, 20)?,
        reference: u32_at(ctx.engine, at, 24)?,
    })
}

/// One `VkRect2D` (`offset.x(0) offset.y(4) extent.width(8) extent.height(12)`)
/// at `base + offset`.
fn read_rect(ctx: &mut HandlerContext<'_>, base: u64, offset: u64) -> Result<(i32, i32, u32, u32)> {
    Ok((
        i32::from_le_bytes(u32_at(ctx.engine, base, offset)?.to_le_bytes()),
        i32::from_le_bytes(u32_at(ctx.engine, base, offset.saturating_add(4))?.to_le_bytes()),
        u32_at(ctx.engine, base, offset.saturating_add(8))?,
        u32_at(ctx.engine, base, offset.saturating_add(12))?,
    ))
}

/// One `f32` field of the guest struct at `base`.
fn f32_at(ctx: &mut HandlerContext<'_>, base: u64, offset: u64) -> Result<f32> {
    super::f32_at(ctx.engine, base, offset)
}

/// Read the colour and depth formats a dynamic-rendering pipeline declares.
///
/// `VkPipelineRenderingCreateInfo` lives in the create info's `pNext` chain:
/// `sType(0) pNext(8) viewMask(16) colorAttachmentCount(20)
/// pColorAttachmentFormats(24) depthAttachmentFormat(32)
/// stencilAttachmentFormat(36)`. `Ok(None)` means no such structure, which is
/// what a pipeline created against a `VkRenderPass` has.
pub(crate) fn read_rendering_formats(
    ctx: &mut HandlerContext<'_>,
    create_info: u64,
) -> Result<Option<(Vec<u32>, Option<u32>)>> {
    // A pNext chain is a guest-linked list; the bound keeps a cycle from
    // turning into an infinite read.
    let mut next = u64_at(ctx.engine, create_info, 8)?;
    for _ in 0..16 {
        if next == 0 {
            return Ok(None);
        }
        if u32_at(ctx.engine, next, 0)? == STRUCTURE_TYPE_PIPELINE_RENDERING_CREATE_INFO {
            let count = u32_at(ctx.engine, next, 20)?;
            let formats_va = u64_at(ctx.engine, next, 24)?;
            let mut formats = Vec::new();
            for index in 0..count.min(8) {
                if formats_va == 0 {
                    break;
                }
                formats.push(u32_at(
                    ctx.engine,
                    formats_va,
                    u64::from(index).saturating_mul(4),
                )?);
            }
            let depth = match u32_at(ctx.engine, next, 32)? {
                0 => None,
                format => Some(format),
            };
            return Ok(Some((formats, depth)));
        }
        next = u64_at(ctx.engine, next, 8)?;
    }
    Ok(None)
}

// ── Building the Metal pipeline ────────────────────────────────────────────

/// The Metal half of one graphics `VkPipeline`.
#[cfg(target_os = "macos")]
pub(crate) struct GraphicsPipeline {
    /// The compiled render pipeline state.
    pub(crate) metal: safe_metal::pipeline::RenderPipelineState,
    /// The depth and stencil tests, when the pass has a depth attachment.
    pub(crate) depth_stencil: Option<safe_metal::depth_stencil::DepthStencilState>,
    /// Which faces are culled.
    pub(crate) cull: safe_metal::render::CullMode,
    /// Which winding is front-facing.
    pub(crate) winding: safe_metal::render::Winding,
    /// How triangles are filled.
    pub(crate) fill: safe_metal::render::FillMode,
    /// The primitive the draw assembles.
    pub(crate) topology: safe_metal::render::PrimitiveType,
    /// The vertex buffer bindings a draw must have bound, as `(slot, stride)`.
    pub(crate) vertex_bindings: Vec<(u32, u32)>,
    /// The viewport the pipeline declares, when the guest does not drive it
    /// with `vkCmdSetViewport`.
    pub(crate) viewport: Option<Viewport>,
    /// The scissor the pipeline declares, on the same terms.
    pub(crate) scissor: Option<Scissor>,
    /// `(constant factor, slope factor, clamp)` depth bias, when enabled.
    pub(crate) depth_bias: Option<(f32, f32, f32)>,
    /// The stencil reference, `(front, back)`.
    pub(crate) stencil_reference: (u32, u32),
    /// The blend constant colour.
    pub(crate) blend_constants: [f32; 4],
    /// How many samples the pipeline was built for.
    pub(crate) sample_count: u32,
}

#[cfg(target_os = "macos")]
impl std::fmt::Debug for GraphicsPipeline {
    /// Names what the pipeline is rather than its Metal handles.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GraphicsPipeline")
            .field("topology", &self.topology)
            .field("cull", &self.cull)
            .field("vertex_bindings", &self.vertex_bindings.len())
            .field("sample_count", &self.sample_count)
            .finish_non_exhaustive()
    }
}

/// The `safe_metal` vertex format one `VkFormat` fetches as.
#[cfg(target_os = "macos")]
fn vertex_format(format: u32) -> Option<safe_metal::pipeline::VertexFormat> {
    use safe_metal::pipeline::VertexFormat;
    Some(match format {
        // `VK_FORMAT_R32_SFLOAT`.
        100 => VertexFormat::Float1,
        // `VK_FORMAT_R32G32_SFLOAT`.
        103 => VertexFormat::Float2,
        // `VK_FORMAT_R32G32B32_SFLOAT`.
        106 => VertexFormat::Float3,
        // `VK_FORMAT_R32G32B32A32_SFLOAT`.
        109 => VertexFormat::Float4,
        // `VK_FORMAT_R16G16_SFLOAT` and `VK_FORMAT_R16G16B16A16_SFLOAT`.
        83 => VertexFormat::Half2,
        97 => VertexFormat::Half4,
        // `VK_FORMAT_R8G8B8A8_UNORM` and `VK_FORMAT_B8G8R8A8_UNORM`.
        37 => VertexFormat::UChar4Normalized,
        44 => VertexFormat::UChar4NormalizedBgra,
        // `VK_FORMAT_R16G16_SINT` and `VK_FORMAT_R16G16B16A16_SINT`.
        82 => VertexFormat::Short2,
        96 => VertexFormat::Short4,
        // `VK_FORMAT_R32_UINT`.
        98 => VertexFormat::UInt1,
        _ => return None,
    })
}

/// The `safe_metal` blend factor one `VkBlendFactor` names.
#[cfg(target_os = "macos")]
fn blend_factor(factor: u32) -> Option<safe_metal::pipeline::BlendFactor> {
    use safe_metal::pipeline::BlendFactor;
    Some(match factor {
        0 => BlendFactor::Zero,
        1 => BlendFactor::One,
        2 => BlendFactor::SourceColor,
        3 => BlendFactor::OneMinusSourceColor,
        4 => BlendFactor::SourceAlpha,
        5 => BlendFactor::OneMinusSourceAlpha,
        6 => BlendFactor::DestinationColor,
        7 => BlendFactor::OneMinusDestinationColor,
        8 => BlendFactor::DestinationAlpha,
        9 => BlendFactor::OneMinusDestinationAlpha,
        10 => BlendFactor::SourceAlphaSaturated,
        11 => BlendFactor::ConstantColor,
        12 => BlendFactor::OneMinusConstantColor,
        13 => BlendFactor::ConstantAlpha,
        14 => BlendFactor::OneMinusConstantAlpha,
        15 => BlendFactor::Source1Color,
        16 => BlendFactor::OneMinusSource1Color,
        18 => BlendFactor::Source1Alpha,
        19 => BlendFactor::OneMinusSource1Alpha,
        _ => return None,
    })
}

/// The `safe_metal` blend operation one `VkBlendOp` names.
#[cfg(target_os = "macos")]
fn blend_operation(op: u32) -> Option<safe_metal::pipeline::BlendOperation> {
    use safe_metal::pipeline::BlendOperation;
    Some(match op {
        0 => BlendOperation::Add,
        1 => BlendOperation::Subtract,
        2 => BlendOperation::ReverseSubtract,
        3 => BlendOperation::Min,
        4 => BlendOperation::Max,
        _ => return None,
    })
}

/// The write mask one `VkColorComponentFlagBits` set names.
#[cfg(target_os = "macos")]
fn write_mask(mask: u32) -> safe_metal::pipeline::ColorWriteMask {
    use safe_metal::pipeline::ColorWriteMask;
    let mut result = ColorWriteMask::NONE;
    if mask & 0x1 != 0 {
        result = result | ColorWriteMask::RED;
    }
    if mask & 0x2 != 0 {
        result = result | ColorWriteMask::GREEN;
    }
    if mask & 0x4 != 0 {
        result = result | ColorWriteMask::BLUE;
    }
    if mask & 0x8 != 0 {
        result = result | ColorWriteMask::ALPHA;
    }
    result
}

/// The `safe_metal` compare function one `VkCompareOp` names.
#[cfg(target_os = "macos")]
fn compare_function(op: u32) -> Option<safe_metal::depth_stencil::CompareFunction> {
    use safe_metal::depth_stencil::CompareFunction;
    Some(match op {
        0 => CompareFunction::Never,
        1 => CompareFunction::Less,
        2 => CompareFunction::Equal,
        3 => CompareFunction::LessEqual,
        4 => CompareFunction::Greater,
        5 => CompareFunction::NotEqual,
        6 => CompareFunction::GreaterEqual,
        7 => CompareFunction::Always,
        _ => return None,
    })
}

/// The `safe_metal` stencil operation one `VkStencilOp` names.
#[cfg(target_os = "macos")]
fn stencil_operation(op: u32) -> Option<safe_metal::depth_stencil::StencilOp> {
    use safe_metal::depth_stencil::StencilOp;
    Some(match op {
        0 => StencilOp::Keep,
        1 => StencilOp::Zero,
        2 => StencilOp::Replace,
        3 => StencilOp::IncrementClamp,
        4 => StencilOp::DecrementClamp,
        5 => StencilOp::Invert,
        6 => StencilOp::IncrementWrap,
        7 => StencilOp::DecrementWrap,
        _ => return None,
    })
}

/// The `safe_metal` render primitive one `VkPrimitiveTopology` assembles.
///
/// `None` for what Metal cannot assemble: a triangle fan has no primitive type,
/// and the patch-list topologies belong to tessellation.
#[cfg(target_os = "macos")]
fn primitive_type(topology: u32) -> Option<safe_metal::render::PrimitiveType> {
    use safe_metal::render::PrimitiveType;
    Some(match topology {
        0 => PrimitiveType::Point,
        1 => PrimitiveType::Line,
        2 => PrimitiveType::LineStrip,
        3 => PrimitiveType::Triangle,
        4 => PrimitiveType::TriangleStrip,
        _ => return None,
    })
}

/// The pipeline's topology *class*, which is what Metal picks its vertex
/// shader's generated code from.
#[cfg(target_os = "macos")]
fn primitive_class(topology: u32) -> safe_metal::pipeline::PrimitiveTopology {
    use safe_metal::pipeline::PrimitiveTopology;
    match topology {
        0 => PrimitiveTopology::Point,
        1 | 2 => PrimitiveTopology::Line,
        _ => PrimitiveTopology::Triangle,
    }
}

/// The cull mode a `VkCullModeFlagBits` set names.
#[cfg(target_os = "macos")]
fn cull_mode(mode: u32) -> safe_metal::render::CullMode {
    use safe_metal::render::CullMode;
    match mode {
        0x1 => CullMode::Front,
        0x2 => CullMode::Back,
        // `VK_CULL_MODE_NONE`, and the both-faces set — which is the same
        // thing, because a triangle's facing is one or the other.
        _ => CullMode::None,
    }
}

/// The Metal pixel format one attachment format maps to.
#[cfg(target_os = "macos")]
fn attachment_format(format: u32) -> Option<safe_metal::texture::PixelFormat> {
    pixel_format(format).map(super::memory::PixelFormatTag::to_safe_metal)
}

/// Build the Metal half of a graphics pipeline.
///
/// `modules` resolves a `VkShaderModule`, so the builder needs no borrow of the
/// object tables and a handler can call it while it is about to insert into
/// them.
///
/// # Errors
///
/// A stage that names no entry point of the right kind, a vertex format or
/// attachment format Metal has no equivalent for, or Metal refusing the
/// pipeline. The caller turns any of them into `VK_ERROR_INVALID_SHADER_NV` —
/// the code Vulkan reserves for "the stage could not be built" — and keeps the
/// pipeline object so its `vkDestroyPipeline` still works.
#[cfg(target_os = "macos")]
pub(crate) fn build(
    spec: &GraphicsSpec,
    modules: &foldhash::HashMap<u64, super::shader::ShaderModule>,
    device: &safe_metal::device::Device,
) -> Result<GraphicsPipeline, String> {
    use safe_metal::pipeline::{ColorAttachment, RenderPipelineDescriptor, RenderPipelineState};

    let vertex_stage = spec
        .vertex
        .as_ref()
        .ok_or_else(|| "a graphics pipeline needs a vertex stage".to_owned())?;
    let vertex_module = modules
        .get(&vertex_stage.module)
        .ok_or_else(|| format!("no shader module {:#x}", vertex_stage.module))?;
    let vertex_entry = stage_entry(vertex_module, vertex_stage, "Vertex")?;
    let vertex_function = super::shader::stage_function(
        vertex_module,
        &vertex_entry,
        safe_metal::library::FunctionKind::Vertex,
    )?;

    let fragment = match spec.fragment.as_ref() {
        Some(stage) => {
            let module = modules
                .get(&stage.module)
                .ok_or_else(|| format!("no shader module {:#x}", stage.module))?;
            let entry = stage_entry(module, stage, "Fragment")?;
            let function = super::shader::stage_function(
                module,
                &entry,
                safe_metal::library::FunctionKind::Fragment,
            )?;
            Some(function)
        }
        None => None,
    };

    let mut description = RenderPipelineDescriptor::new(vertex_function)
        .with_primitive_topology(primitive_class(spec.topology))
        .with_sample_count(spec.sample_count)
        .with_alpha_to_coverage(spec.alpha_to_coverage)
        .with_rasterization(!spec.discard);
    if let Some(fragment) = fragment {
        description = description.with_fragment_function(fragment);
    }
    if !spec.attributes.is_empty() || !spec.bindings.is_empty() {
        description = description.with_vertex_descriptor(vertex_descriptor(spec)?);
    }

    // Metal needs a format for every colour slot the fragment shader writes,
    // and a pipeline built against a `VkRenderPass` learns them from the pass.
    // `VK_FORMAT_UNDEFINED` in a dynamic-rendering description means "nothing
    // here" but Metal still needs a format, so an RGBA8 slot stands in and the
    // pass's own validation decides whether that mattered.
    let count = spec
        .color_formats
        .len()
        .max(usize::try_from(spec.color_attachment_count).unwrap_or(0));
    for index in 0..count.min(8) {
        let format = match spec.color_formats.get(index).copied() {
            Some(format) if format != 0 => attachment_format(format)
                .ok_or_else(|| format!("attachment format {format} has no Metal equivalent"))?,
            _ => safe_metal::texture::PixelFormat::Bgra8Unorm,
        };
        let mut attachment = ColorAttachment::new(format);
        if let Some(blend) = spec
            .blend_attachments
            .iter()
            .find(|entry| entry.index == u32::try_from(index).unwrap_or(u32::MAX))
        {
            attachment = attachment.with_write_mask(write_mask(blend.write_mask));
            if blend.blend {
                let blend_state = blend_state(blend).ok_or_else(|| {
                    "a blend factor or operation Metal has no equivalent for".to_owned()
                })?;
                attachment = attachment.with_blending(blend_state);
            }
        }
        description = description.with_color_attachment(index, attachment);
    }

    let depth_format = spec
        .depth_format
        .and_then(attachment_format)
        .filter(|format| format.is_depth());
    if let Some(format) = depth_format {
        description = description.with_depth_format(format);
        if format.has_stencil() {
            description = description.with_stencil_format(format);
        }
    }

    let metal = RenderPipelineState::new(device, &description)
        .map_err(|error| format!("Metal render pipeline: {error}"))?;

    let depth_stencil = match spec.depth {
        Some(depth) if depth_format.is_some() => Some(build_depth_stencil(&depth, device)?),
        _ => None,
    };

    let mut vertex_bindings: Vec<(u32, u32)> = spec
        .bindings
        .iter()
        .map(|binding| (binding.binding, binding.stride))
        .collect();
    vertex_bindings.sort_unstable();

    let stencil_reference = spec.depth.map_or((0, 0), |depth| {
        (depth.front.reference, depth.back.reference)
    });

    Ok(GraphicsPipeline {
        metal,
        depth_stencil,
        cull: cull_mode(spec.cull_mode),
        winding: if spec.front_face == 0 {
            safe_metal::render::Winding::Clockwise
        } else {
            safe_metal::render::Winding::CounterClockwise
        },
        fill: if spec.polygon_mode == 1 {
            safe_metal::render::FillMode::Lines
        } else {
            safe_metal::render::FillMode::Fill
        },
        topology: primitive_type(spec.topology)
            .ok_or_else(|| format!("topology {} has no Metal primitive", spec.topology))?,
        vertex_bindings,
        viewport: (!spec.dynamic_viewport())
            .then_some(spec.viewport)
            .flatten(),
        scissor: (!spec.dynamic_scissor()).then_some(spec.scissor).flatten(),
        depth_bias: spec.depth_bias,
        stencil_reference,
        blend_constants: spec.blend_constants,
        sample_count: spec.sample_count,
    })
}

/// The entry point a stage refers to, from the module's translation.
#[cfg(target_os = "macos")]
fn stage_entry(
    module: &super::shader::ShaderModule,
    stage: &StageSpec,
    wanted: &str,
) -> Result<super::shader::EntryPoint, String> {
    let entry = if stage.entry.is_empty() {
        module.sole_entry_point().cloned()
    } else {
        module.entry_point(&stage.entry).cloned()
    };
    let entry =
        entry.ok_or_else(|| format!("{wanted} stage names no entry point this module has"))?;
    if entry.stage != wanted {
        return Err(format!(
            "{wanted} stage resolved to a {} entry point",
            entry.stage
        ));
    }
    Ok(entry)
}

/// The vertex fetch description a pipeline's input state asks for.
#[cfg(target_os = "macos")]
fn vertex_descriptor(
    spec: &GraphicsSpec,
) -> Result<safe_metal::pipeline::VertexDescriptor, String> {
    use safe_metal::pipeline::{VertexAttribute, VertexBufferLayout, VertexDescriptor};

    let mut descriptor = VertexDescriptor::new();
    for binding in &spec.bindings {
        descriptor = descriptor.with_layout(if binding.input_rate == 1 {
            VertexBufferLayout::per_instance(
                u64::from(binding.binding),
                u64::from(binding.stride),
                1,
            )
        } else {
            VertexBufferLayout::new(u64::from(binding.binding), u64::from(binding.stride))
        });
    }

    // Metal's attribute index is the attribute's position in the list, so a
    // shader whose `Location`s skip a number gets a placeholder at the missing
    // index: `safe_metal` bounds-checks a fetch, so a shader that declares
    // nothing there never reads it.
    let mut attributes = spec.attributes.clone();
    attributes.sort_by_key(|attribute| attribute.location);
    let highest = attributes
        .last()
        .map(|attribute| attribute.location)
        .unwrap_or(0);
    let placeholder_binding = attributes.first().map_or(0, |attribute| attribute.binding);
    for location in 0..=highest.min(30) {
        let attribute = match attributes
            .iter()
            .find(|attribute| attribute.location == location)
        {
            Some(attribute) => {
                let format = vertex_format(attribute.format).ok_or_else(|| {
                    format!("vertex format {} has no Metal fetch", attribute.format)
                })?;
                VertexAttribute::new(
                    format,
                    u64::from(attribute.offset),
                    u64::from(attribute.binding),
                )
            }
            None => VertexAttribute::new(
                safe_metal::pipeline::VertexFormat::Float1,
                0,
                u64::from(placeholder_binding),
            ),
        };
        descriptor = descriptor.with_attribute(attribute);
    }
    Ok(descriptor)
}

/// The blending one `VkPipelineColorBlendAttachmentState` asks for.
#[cfg(target_os = "macos")]
fn blend_state(blend: &BlendAttachment) -> Option<safe_metal::pipeline::BlendState> {
    Some(safe_metal::pipeline::BlendState {
        src_rgb: blend_factor(blend.src_color)?,
        dst_rgb: blend_factor(blend.dst_color)?,
        rgb_op: blend_operation(blend.color_op)?,
        src_alpha: blend_factor(blend.src_alpha)?,
        dst_alpha: blend_factor(blend.dst_alpha)?,
        alpha_op: blend_operation(blend.alpha_op)?,
    })
}

/// The depth and stencil state one `VkPipelineDepthStencilStateCreateInfo`
/// asks for.
#[cfg(target_os = "macos")]
fn build_depth_stencil(
    depth: &DepthSpec,
    device: &safe_metal::device::Device,
) -> Result<safe_metal::depth_stencil::DepthStencilState, String> {
    use safe_metal::depth_stencil::{DepthStencilDescriptor, DepthStencilState};

    let mut descriptor = DepthStencilDescriptor::new()
        .with_depth_compare(
            compare_function(depth.compare)
                .unwrap_or(safe_metal::depth_stencil::CompareFunction::Always),
        )
        // Vulkan disables depth writes whenever the depth test is off.
        .with_depth_write(depth.test && depth.write);
    if depth.stencil_test {
        descriptor = descriptor
            .with_front_stencil(stencil_descriptor(&depth.front)?)
            .with_back_stencil(stencil_descriptor(&depth.back)?);
    }
    DepthStencilState::new(device, &descriptor)
        .map_err(|error| format!("Metal depth/stencil state: {error}"))
}

/// One face of a stencil test.
#[cfg(target_os = "macos")]
fn stencil_descriptor(
    face: &StencilFace,
) -> Result<safe_metal::depth_stencil::StencilDescriptor, String> {
    let operation = |op: u32| {
        stencil_operation(op)
            .ok_or_else(|| format!("stencil operation {op} has no Metal equivalent"))
    };
    Ok(safe_metal::depth_stencil::StencilDescriptor {
        compare: compare_function(face.compare)
            .unwrap_or(safe_metal::depth_stencil::CompareFunction::Always),
        stencil_fail: operation(face.fail)?,
        depth_fail: operation(face.depth_fail)?,
        depth_stencil_pass: operation(face.pass)?,
        read_mask: face.compare_mask.min(0xff),
        write_mask: face.write_mask.min(0xff),
    })
}

// ── Replaying one render scope ─────────────────────────────────────────────

/// How many counters a pipeline-statistics query reports.
///
/// `VkQueryPipelineStatisticFlagBits` names eleven: input-assembly vertices and
/// primitives, vertex, geometry and tessellation invocations, clipping
/// invocations and primitives, fragment invocations, and compute invocations.
pub(crate) const STATISTIC_COUNT: usize = 11;

/// What one render scope did.
#[derive(Debug, Default)]
pub(crate) struct PassOutcome {
    /// Vertices the scope's draws assembled.
    pub(crate) vertices: u64,
    /// Primitives those vertices assembled.
    pub(crate) primitives: u64,
    /// Pipeline statistics, per `(pool, query)`, for the pools a counts query
    /// was open on during the scope.
    pub(crate) statistics: Vec<(u64, u32, [u64; STATISTIC_COUNT])>,
}

/// Replay one render scope onto a Metal render encoder.
///
/// `commands` is the recorded list from the scope's begin to its end,
/// inclusive. `Ok` with zero work means the pass could not be executed at all:
/// no attachment this host can draw into, which is the documented answer for a
/// host with no GPU and for an attachment format Metal cannot render.
///
/// # Errors
///
/// Metal refused the encoder. The caller turns it into `VK_ERROR_DEVICE_LOST`,
/// which is what a lost device is.
#[cfg(target_os = "macos")]
pub(crate) fn replay_pass(
    state: &super::VulkanState,
    command_buffer: &safe_metal::command::CommandBuffer,
    target: &PassTarget,
    commands: &[Recorded],
) -> Result<PassOutcome> {
    let mut outcome = PassOutcome::default();
    let Some(mut scope) = RenderScope::open(state, command_buffer, target, commands)? else {
        return Ok(outcome);
    };
    // Pool statistics are accumulated here rather than in the state, because
    // the encoder borrows the state for the pass's whole life.
    let mut open_statistics: Vec<(u64, u32, [u64; STATISTIC_COUNT])> = Vec::new();

    for command in commands {
        match command {
            // A secondary command buffer that re-declares the pass it is
            // recorded into: the scope is already open, so re-opening it would
            // be a second encoder for the same attachments.
            Recorded::BeginPass { .. } => {}
            Recorded::EndPass => {}
            // Binding and viewport commands change the recording state, and a
            // draw carries the state it was recorded with, so replaying them
            // again would be the same answer twice. They stay in the list so a
            // malformed one is loud at the call that made it.
            Recorded::SetViewport { .. }
            | Recorded::SetScissor { .. }
            | Recorded::BindVertexBuffers { .. }
            | Recorded::BindIndexBuffer { .. } => {}
            Recorded::Draw { state: draw, mode } => match scope.draw(draw, *mode) {
                Ok((vertices, primitives)) => {
                    outcome.vertices = outcome.vertices.saturating_add(vertices);
                    outcome.primitives = outcome.primitives.saturating_add(primitives);
                    for (_, _, counts) in &mut open_statistics {
                        counts[0] = counts[0].saturating_add(vertices);
                        counts[1] = counts[1].saturating_add(primitives);
                        counts[2] = counts[2].saturating_add(vertices);
                    }
                }
                Err(error) => tracing::debug!(target: "wiegui", %error, "Vulkan draw skipped"),
            },
            Recorded::BeginQuery { pool, query } => {
                if is_statistics_pool(state, *pool) {
                    open_statistics.push((*pool, *query, [0; STATISTIC_COUNT]));
                }
                scope.begin_query(*pool, *query);
            }
            Recorded::EndQuery { pool, query } => {
                scope.end_query(*pool, *query);
                if let Some(index) = open_statistics
                    .iter()
                    .position(|(open, query_open, _)| *open == *pool && *query_open == *query)
                {
                    let (pool, query, counts) = open_statistics.remove(index);
                    outcome.statistics.push((pool, query, counts));
                }
            }
            // A timestamp inside a scope is taken at submission, not encoded:
            // `safe_metal` exposes no `sampleCountersInBuffer`.
            Recorded::WriteTimestamp { .. } => {}
            // Vulkan forbids these inside a render pass, so a list that holds
            // one is malformed and the command is dropped rather than failing
            // the submission the guest's other work is in.
            Recorded::Dispatch { .. }
            | Recorded::DispatchIndirect { .. }
            | Recorded::CopyBuffer { .. }
            | Recorded::FillBuffer { .. }
            | Recorded::UpdateBuffer { .. }
            | Recorded::CopyBufferToImage { .. }
            | Recorded::CopyImageToBuffer { .. }
            | Recorded::CopyImage { .. }
            | Recorded::ResetQueryPool { .. }
            | Recorded::ExecuteCommands { .. } => {}
        }
    }
    scope.finish();
    Ok(outcome)
}

/// Whether `pool` counts pipeline statistics.
#[cfg(target_os = "macos")]
fn is_statistics_pool(state: &super::VulkanState, pool: u64) -> bool {
    state
        .query_pools
        .get(&pool)
        .is_some_and(|record| record.query_type == super::query::TYPE_PIPELINE_STATISTICS)
}

/// One open render pass, and the state the draws inside it use.
#[cfg(target_os = "macos")]
struct RenderScope<'a> {
    /// The object tables, held for the pass's whole life because the encoder
    /// borrows the textures the pass draws into.
    state: &'a super::VulkanState,
    /// The open encoder, or `None` once the pass has ended.
    encoder: Option<safe_metal::render::RenderEncoder<'a>>,
    /// The pass width, for the default viewport.
    width: u32,
    /// The pass height, for the default viewport.
    height: u32,
}

#[cfg(target_os = "macos")]
impl<'a> RenderScope<'a> {
    /// Resolve the attachments and open the encoder.
    ///
    /// `None` when the pass has no attachment this host can draw into, which is
    /// the CPU-only and compressed-attachment case: the commands are dropped
    /// rather than failing the submission, because a guest that recorded into a
    /// format this host cannot render into has nothing better available.
    fn open(
        state: &'a super::VulkanState,
        command_buffer: &'a safe_metal::command::CommandBuffer,
        target: &PassTarget,
        commands: &[Recorded],
    ) -> Result<Option<Self>> {
        use safe_metal::render::{
            ColorAttachment, ColorLoad, DepthAttachment, DepthLoad, RenderPassDescriptor,
            StencilAttachment, StencilLoad,
        };

        // A pass into a swapchain image is one frame of that swapchain's
        // target: the frame is counted before encoding and completed at
        // `vkQueuePresentKHR`, which is what makes the presenter wait for the
        // GPU rather than read a half-drawn surface.
        begin_frame(state, target);
        let attachments = resolve_attachments(state, target);
        if attachments.colors.is_empty() && attachments.depth.is_none() {
            tracing::debug!(
                target: "wiegui",
                "Vulkan render pass skipped: no attachment this host can draw into"
            );
            return Ok(None);
        }

        let mut descriptor = RenderPassDescriptor::new();
        for color in &attachments.colors {
            let attachment = ColorAttachment::new(color.texture).with_store(color.store);
            let attachment = match color.clear {
                Some(clear) => attachment.with_load(ColorLoad::Clear {
                    red: clear[0],
                    green: clear[1],
                    blue: clear[2],
                    alpha: clear[3],
                }),
                None => attachment.with_load(ColorLoad::Load),
            };
            if descriptor.push_color(attachment).is_err() {
                return Ok(None);
            }
        }
        if let Some(depth) = attachments.depth.as_ref() {
            let attachment = DepthAttachment::new(depth.texture).with_store(depth.store);
            descriptor.set_depth(match depth.depth_clear {
                Some(value) => attachment.with_load(DepthLoad::Clear(value)),
                None => attachment.with_load(DepthLoad::Load),
            });
        }
        if let Some(stencil) = attachments.stencil.as_ref() {
            let attachment = StencilAttachment::new(stencil.texture).with_store(stencil.store);
            descriptor.set_stencil(match stencil.stencil_clear {
                Some(value) => attachment.with_load(StencilLoad::Clear(value)),
                None => attachment.with_load(StencilLoad::Load),
            });
        }
        if let Some(buffer) = visibility_buffer(state, commands) {
            descriptor.visibility_result_buffer(buffer);
        }

        let encoder = safe_metal::render::begin(command_buffer, &descriptor)
            .map_err(|error| anyhow::anyhow!("Metal render pass: {error}"))?;
        Ok(Some(Self {
            state,
            encoder: Some(encoder),
            width: attachments.area.0,
            height: attachments.area.1,
        }))
    }

    /// The encoder, or an error once the pass has ended.
    fn encoder(&mut self) -> Result<&mut safe_metal::render::RenderEncoder<'a>> {
        self.encoder
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("render pass already ended"))
    }

    /// Start counting passing samples into `query` of `pool`.
    fn begin_query(&mut self, pool: u64, query: u32) {
        let Some(record) = self.state.query_pools.get(&pool) else {
            return;
        };
        if record.query_type != super::query::TYPE_OCCLUSION {
            return;
        }
        let offset = u32::try_from(u64::from(query).saturating_mul(8)).unwrap_or(u32::MAX);
        if let Ok(encoder) = self.encoder()
            && let Err(error) = encoder
                .set_visibility_result_mode(safe_metal::query::VisibilityMode::Counting, offset)
        {
            tracing::debug!(target: "wiegui", %error, "vkCmdBeginQuery skipped");
        }
    }

    /// Stop counting.
    fn end_query(&mut self, pool: u64, query: u32) {
        let Some(record) = self.state.query_pools.get(&pool) else {
            return;
        };
        if record.query_type != super::query::TYPE_OCCLUSION {
            return;
        }
        let offset = u32::try_from(u64::from(query).saturating_mul(8)).unwrap_or(u32::MAX);
        if let Ok(encoder) = self.encoder()
            && let Err(error) = encoder
                .set_visibility_result_mode(safe_metal::query::VisibilityMode::Disabled, offset)
        {
            tracing::debug!(target: "wiegui", %error, "vkCmdEndQuery skipped");
        }
    }

    /// Bind the draw's pipeline, resources and rasterisation state, then issue
    /// the draw.
    ///
    /// Answers `(vertices, primitives)` the draw assembled, which is what a
    /// pipeline-statistics query reports.
    fn draw(&mut self, draw: &DrawState, mode: DrawMode) -> Result<(u64, u64)> {
        let pipeline = self
            .state
            .pipelines
            .get(&draw.bindings.pipeline)
            .filter(|pipeline| pipeline.kind == PipelineKind::Graphics);
        let Some(pipeline) = pipeline else {
            anyhow::bail!("no graphics pipeline bound");
        };
        let Some(graphics) = pipeline.graphics.as_ref() else {
            anyhow::bail!(
                "pipeline {:#x} has no Metal render state",
                draw.bindings.pipeline
            );
        };
        let topology = graphics.topology;

        {
            let encoder = self.encoder()?;
            encoder
                .set_pipeline(&graphics.metal)
                .map_err(|error| anyhow::anyhow!("Metal pipeline bind: {error}"))?;
            if let Some(depth_stencil) = graphics.depth_stencil.as_ref() {
                encoder
                    .set_depth_stencil_state(depth_stencil)
                    .map_err(|error| anyhow::anyhow!("Metal depth/stencil bind: {error}"))?;
            }
            encoder
                .set_cull_mode(graphics.cull)
                .map_err(|error| anyhow::anyhow!("Metal cull mode: {error}"))?;
            encoder
                .set_front_facing_winding(graphics.winding)
                .map_err(|error| anyhow::anyhow!("Metal winding: {error}"))?;
            encoder
                .set_triangle_fill_mode(graphics.fill)
                .map_err(|error| anyhow::anyhow!("Metal fill mode: {error}"))?;
            encoder
                .set_blend_color(graphics.blend_constants)
                .map_err(|error| anyhow::anyhow!("Metal blend colour: {error}"))?;
            encoder
                .set_stencil_reference(graphics.stencil_reference.0, graphics.stencil_reference.1)
                .map_err(|error| anyhow::anyhow!("Metal stencil reference: {error}"))?;
            if let Some((constant, slope, clamp)) = graphics.depth_bias {
                encoder
                    .set_depth_bias(constant, slope, clamp)
                    .map_err(|error| anyhow::anyhow!("Metal depth bias: {error}"))?;
            }
        }

        // The state reference is copied out, and the bound buffers with it:
        // `self.encoder()` borrows `self` mutably, and nothing borrowed from
        // `self` can be alive across that.
        let state = self.state;
        let bound = draw.vertex_buffers.clone();
        let bindings = graphics.vertex_bindings.clone();
        for (binding, _stride) in &bindings {
            let Some((_, buffer, offset)) = bound.iter().find(|(slot, _, _)| slot == binding)
            else {
                anyhow::bail!("vertex buffer {binding} is not bound");
            };
            let Some((metal, base)) = super::memory::gpu_window(state, *buffer) else {
                anyhow::bail!("vertex buffer {binding} has no GPU allocation");
            };
            self.encoder()?
                .set_vertex_buffer(*binding, metal, base.saturating_add(*offset))
                .map_err(|error| anyhow::anyhow!("Metal vertex buffer {binding}: {error}"))?;
        }

        self.apply_viewport(draw, graphics.viewport, graphics.scissor)?;
        bind_resources(state, self.encoder()?, pipeline, draw)?;
        let index = draw.index_buffer.and_then(|(buffer, offset, index_type)| {
            super::memory::gpu_window(state, buffer)
                .map(|(metal, base)| (metal, base, offset, index_type))
        });
        let encoder = self.encoder()?;

        match mode {
            DrawMode::Vertices {
                first_vertex,
                vertex_count,
                instance_count,
                first_instance,
            } => {
                encoder
                    .draw_primitives(
                        topology,
                        first_vertex,
                        vertex_count,
                        instance_count,
                        first_instance,
                    )
                    .map_err(|error| anyhow::anyhow!("Metal draw: {error}"))?;
                let vertices = u64::from(vertex_count).saturating_mul(u64::from(instance_count));
                Ok((vertices, primitives(topology, vertices)))
            }
            DrawMode::Indices {
                first_index,
                index_count,
                vertex_offset,
                instance_count,
                first_instance,
            } => {
                let Some((metal, base, offset, index_type)) = index else {
                    anyhow::bail!("no index buffer bound, or it has no GPU allocation");
                };
                let index_type = if index_type == 0 {
                    safe_metal::render::IndexType::U16
                } else {
                    safe_metal::render::IndexType::U32
                };
                // `first_index` counts indices; Metal's offset counts bytes.
                let index_size = match index_type {
                    safe_metal::render::IndexType::U16 => 2_u64,
                    safe_metal::render::IndexType::U32 => 4,
                };
                let bytes = base
                    .saturating_add(offset)
                    .saturating_add(u64::from(first_index).saturating_mul(index_size));
                encoder
                    .draw_indexed_primitives_scan(
                        topology,
                        index_count,
                        index_type,
                        metal,
                        bytes,
                        instance_count,
                        vertex_offset,
                        first_instance,
                    )
                    .map_err(|error| anyhow::anyhow!("Metal indexed draw: {error}"))?;
                let vertices = u64::from(index_count).saturating_mul(u64::from(instance_count));
                Ok((vertices, primitives(topology, vertices)))
            }
        }
    }

    /// Apply the guest's viewport and scissor, or the pipeline's own, or the
    /// whole attachment when neither names one.
    ///
    /// Metal rejects a viewport outside `0..=1` in depth and a non-finite one,
    /// both of which a Vulkan viewport may hold; such a viewport falls back to
    /// the whole attachment rather than dropping the draw, because the guest's
    /// geometry is still inside some rectangle.
    fn apply_viewport(
        &mut self,
        draw: &DrawState,
        pipeline_viewport: Option<Viewport>,
        pipeline_scissor: Option<Scissor>,
    ) -> Result<()> {
        let (target_width, target_height) = (self.width, self.height);
        let width = f64::from(target_width);
        let height = f64::from(target_height);
        let viewport = draw.viewport.or(pipeline_viewport).unwrap_or(Viewport {
            x: 0.0,
            y: 0.0,
            width: target_width as f32,
            height: target_height as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        });
        let (x, y, scissor_width, scissor_height) = match draw.scissor.or(pipeline_scissor) {
            Some(scissor) => (
                u32::try_from(scissor.x.max(0)).unwrap_or(0),
                u32::try_from(scissor.y.max(0)).unwrap_or(0),
                scissor.width,
                scissor.height,
            ),
            None => (0, 0, target_width, target_height),
        };
        let encoder = self.encoder()?;
        let applied = encoder.set_viewport(
            f64::from(viewport.x),
            f64::from(viewport.y),
            f64::from(viewport.width),
            f64::from(viewport.height),
            f64::from(viewport.min_depth.clamp(0.0, 1.0)),
            f64::from(viewport.max_depth.clamp(0.0, 1.0)),
        );
        if applied.is_err() {
            encoder
                .set_viewport(0.0, 0.0, width, height, 0.0, 1.0)
                .map_err(|error| anyhow::anyhow!("Metal viewport: {error}"))?;
        }
        encoder
            .set_scissor(x, y, scissor_width, scissor_height)
            .map_err(|error| anyhow::anyhow!("Metal scissor: {error}"))?;
        Ok(())
    }

    /// End the pass.
    fn finish(mut self) {
        if let Some(encoder) = self.encoder.take() {
            encoder.end();
        }
    }
}

/// Count one frame of the target a scope draws into, when it draws into a
/// swapchain image.
#[cfg(target_os = "macos")]
fn begin_frame(state: &super::VulkanState, target: &PassTarget) {
    for view in attachment_views(state, target) {
        let Some(image) = state.image_views.get(&view).map(|view| view.image) else {
            continue;
        };
        if let Some((target, _)) = super::wsi::swapchain_slot(state, image) {
            target.frame_started();
            return;
        }
    }
}

/// Every `VkImageView` a pass names, colour attachments first.
#[cfg(target_os = "macos")]
fn attachment_views(state: &super::VulkanState, target: &PassTarget) -> Vec<u64> {
    match target {
        PassTarget::Framebuffer { framebuffer, .. } => state
            .framebuffers
            .get(framebuffer)
            .map(|framebuffer| framebuffer.attachments.clone())
            .unwrap_or_default(),
        PassTarget::Dynamic {
            colors,
            depth,
            stencil,
            ..
        } => colors
            .iter()
            .map(|color| color.view)
            .chain(depth.iter().map(|depth| depth.view))
            .chain(stencil.iter().map(|stencil| stencil.view))
            .collect(),
    }
}

/// How many primitives `vertices` assembles under `topology`.
#[cfg(target_os = "macos")]
fn primitives(topology: safe_metal::render::PrimitiveType, vertices: u64) -> u64 {
    use safe_metal::render::PrimitiveType;
    match topology {
        PrimitiveType::Point => vertices,
        PrimitiveType::Line => vertices / 2,
        PrimitiveType::LineStrip => vertices.saturating_sub(1),
        PrimitiveType::Triangle => vertices / 3,
        PrimitiveType::TriangleStrip => vertices.saturating_sub(2),
    }
}

/// The one attachment set a pass draws into.
#[cfg(target_os = "macos")]
struct ResolvedAttachments<'a> {
    /// The colour attachments, in pass order.
    colors: Vec<ResolvedColor<'a>>,
    /// The depth attachment.
    depth: Option<ResolvedDepth<'a>>,
    /// The stencil attachment.
    stencil: Option<ResolvedDepth<'a>>,
    /// The pass extent, `(width, height)`.
    area: (u32, u32),
}

/// One colour attachment resolved to a Metal texture.
#[cfg(target_os = "macos")]
struct ResolvedColor<'a> {
    /// The texture the pass draws into.
    texture: &'a safe_metal::texture::Texture,
    /// The clear colour, or `None` for "keep what is there".
    clear: Option<[f32; 4]>,
    /// What Metal does with the attachment after the pass.
    store: safe_metal::render::StoreAction,
}

/// One depth or stencil attachment resolved to a Metal texture.
#[cfg(target_os = "macos")]
struct ResolvedDepth<'a> {
    /// The texture the pass tests against.
    texture: &'a safe_metal::texture::Texture,
    /// The clear depth, or `None` for "keep what is there".
    depth_clear: Option<f32>,
    /// The clear stencil, or `None` for "keep what is there".
    stencil_clear: Option<u32>,
    /// What Metal does with the attachment after the pass.
    store: safe_metal::render::StoreAction,
}

/// Resolve a pass description to Metal textures.
#[cfg(target_os = "macos")]
fn resolve_attachments<'a>(
    state: &'a super::VulkanState,
    target: &PassTarget,
) -> ResolvedAttachments<'a> {
    let mut resolved = ResolvedAttachments {
        colors: Vec::new(),
        depth: None,
        stencil: None,
        area: (1, 1),
    };

    match target {
        PassTarget::Framebuffer {
            render_pass,
            framebuffer,
            area,
            clears,
        } => {
            let Some(record) = state.framebuffers.get(framebuffer) else {
                return resolved;
            };
            let pass = state.render_passes.get(render_pass);
            resolved.area = (area.2.max(1), area.3.max(1));
            // A pass with no declared subpass references — which is what a
            // malformed or truncated create info produces — still draws into
            // every non-depth attachment.
            let color_refs: Vec<u32> = match pass {
                Some(pass) if !pass.color_refs.is_empty() => pass.color_refs.clone(),
                _ => (0..u32::try_from(record.attachments.len()).unwrap_or(0)).collect(),
            };
            for reference in &color_refs {
                let index = usize::try_from(*reference).unwrap_or(usize::MAX);
                let Some(texture) = record
                    .attachments
                    .get(index)
                    .and_then(|view| target_texture(state, *view))
                else {
                    continue;
                };
                if texture.pixel_format().is_depth() {
                    continue;
                }
                let clear = pass
                    .and_then(|pass| pass.load_op(*reference))
                    .is_some_and(|load| load == LOAD_OP_CLEAR);
                resolved.colors.push(ResolvedColor {
                    texture,
                    clear: if clear {
                        clear_color(clears.get(index).copied())
                    } else {
                        None
                    },
                    store: store_action(pass.and_then(|pass| pass.store_op(*reference))),
                });
            }
            if let Some((index, texture)) =
                pass.and_then(|pass| pass.depth_ref).and_then(|reference| {
                    let index = usize::try_from(reference).unwrap_or(usize::MAX);
                    record
                        .attachments
                        .get(index)
                        .and_then(|view| target_texture(state, *view))
                        .map(|texture| (index, texture))
                })
            {
                let clear = pass
                    .and_then(|pass| pass.load_op(u32::try_from(index).unwrap_or(u32::MAX)))
                    .is_some_and(|load| load == LOAD_OP_CLEAR);
                let values = clears.get(index).copied();
                let store = store_action(
                    pass.and_then(|pass| pass.store_op(u32::try_from(index).unwrap_or(u32::MAX))),
                );
                resolved.depth = Some(ResolvedDepth {
                    texture,
                    depth_clear: if clear {
                        values.map(|values| {
                            f32::from_le_bytes([values[0], values[1], values[2], values[3]])
                        })
                    } else {
                        None
                    },
                    stencil_clear: None,
                    store,
                });
                // A combined depth-stencil format is one attachment with two
                // aspects, so the stencil clear is the same value's high half.
                if texture.pixel_format().has_stencil() {
                    resolved.stencil = Some(ResolvedDepth {
                        texture,
                        depth_clear: None,
                        stencil_clear: if clear {
                            values.map(|values| u32::from(values[4]))
                        } else {
                            None
                        },
                        store,
                    });
                }
            }
        }
        PassTarget::Dynamic {
            colors,
            depth,
            stencil,
            area,
        } => {
            resolved.area = (area.2.max(1), area.3.max(1));
            for attachment in colors {
                let Some(texture) = target_texture(state, attachment.view) else {
                    continue;
                };
                if texture.pixel_format().is_depth() {
                    continue;
                }
                resolved.colors.push(ResolvedColor {
                    texture,
                    clear: if attachment.load == LOAD_OP_CLEAR {
                        clear_color(Some(attachment.clear))
                    } else {
                        None
                    },
                    store: store_action(Some(attachment.store)),
                });
            }
            if let Some(attachment) = depth.as_ref()
                && let Some(texture) = target_texture(state, attachment.view)
            {
                resolved.depth = Some(ResolvedDepth {
                    texture,
                    depth_clear: if attachment.load == LOAD_OP_CLEAR {
                        Some(f32::from_le_bytes([
                            attachment.clear[0],
                            attachment.clear[1],
                            attachment.clear[2],
                            attachment.clear[3],
                        ]))
                    } else {
                        None
                    },
                    stencil_clear: None,
                    store: store_action(Some(attachment.store)),
                });
            }
            if let Some(attachment) = stencil.as_ref()
                && let Some(texture) = target_texture(state, attachment.view)
            {
                resolved.stencil = Some(ResolvedDepth {
                    texture,
                    depth_clear: None,
                    stencil_clear: if attachment.load == LOAD_OP_CLEAR {
                        Some(u32::from(attachment.clear[4]))
                    } else {
                        None
                    },
                    store: store_action(Some(attachment.store)),
                });
            }
        }
    }
    resolved
}

/// `VK_ATTACHMENT_LOAD_OP_CLEAR`.
const LOAD_OP_CLEAR: u32 = 1;

/// The store action one `VkAttachmentStoreOp` names.
#[cfg(target_os = "macos")]
fn store_action(store: Option<u32>) -> safe_metal::render::StoreAction {
    // `VK_ATTACHMENT_STORE_OP_DONT_CARE` (1) lets an implementation skip the
    // store, but a swapchain's contents are what gets presented and a depth
    // buffer the guest reuses across passes keeps its contents, so the store
    // always happens.
    let _ = store;
    safe_metal::render::StoreAction::Store
}

/// The four `f32` of a `VkClearColorValue`.
#[cfg(target_os = "macos")]
fn clear_color(value: Option<ClearValue>) -> Option<[f32; 4]> {
    let value = value?;
    Some([
        f32::from_le_bytes([value[0], value[1], value[2], value[3]]),
        f32::from_le_bytes([value[4], value[5], value[6], value[7]]),
        f32::from_le_bytes([value[8], value[9], value[10], value[11]]),
        f32::from_le_bytes([value[12], value[13], value[14], value[15]]),
    ])
}

/// The Metal texture an image view names.
///
/// A swapchain image has no texture of its own — the presentation engine owns
/// the surface — so the render target's texture for that rotation slot is the
/// answer.
#[cfg(target_os = "macos")]
pub(crate) fn target_texture(
    state: &super::VulkanState,
    view: u64,
) -> Option<&safe_metal::texture::Texture> {
    let image = state.image_views.get(&view)?.image;
    if let Some(texture) = state
        .images
        .get(&image)
        .and_then(|record| record.texture.as_ref())
    {
        return Some(texture);
    }
    super::wsi::swapchain_texture(state, image)
}

/// The pool buffer a scope's occlusion queries count into.
#[cfg(target_os = "macos")]
fn visibility_buffer<'a>(
    state: &'a super::VulkanState,
    commands: &[Recorded],
) -> Option<&'a safe_metal::buffer::Buffer> {
    commands.iter().find_map(|command| match command {
        Recorded::BeginQuery { pool, .. } => state
            .query_pools
            .get(pool)
            .and_then(super::query::QueryPool::metal_buffer),
        _ => None,
    })
}

/// Bind one draw's descriptor set resources, to both stages, and its push
/// constants.
///
/// A buffer or texture the shader does not declare is still bound: Metal
/// ignores an argument slot the shader never reads, and the mapping in
/// [`super::shader`] does not say which stage reads what.
#[cfg(target_os = "macos")]
fn bind_resources(
    state: &super::VulkanState,
    encoder: &mut safe_metal::render::RenderEncoder<'_>,
    pipeline: &PipelineObject,
    draw: &DrawState,
) -> Result<()> {
    use super::shader::BindingKind;

    for slot in &pipeline.bindings {
        let Some((_, set_handle)) = draw
            .bindings
            .sets
            .iter()
            .find(|(index, _)| *index == slot.set)
        else {
            continue;
        };
        let Some(set) = state.descriptor_sets.get(set_handle) else {
            continue;
        };
        match slot.kind {
            BindingKind::Buffer => {
                let Some((buffer, offset, _range)) = super::pipeline::buffer_of(set, slot.binding)
                else {
                    continue;
                };
                let Some((metal, base)) = super::memory::gpu_window(state, buffer) else {
                    continue;
                };
                let at = base.saturating_add(offset);
                encoder
                    .set_vertex_buffer(slot.slot, metal, at)
                    .map_err(|error| {
                        anyhow::anyhow!("Metal vertex buffer {}: {error}", slot.slot)
                    })?;
                encoder
                    .set_fragment_buffer(slot.slot, metal, at)
                    .map_err(|error| {
                        anyhow::anyhow!("Metal fragment buffer {}: {error}", slot.slot)
                    })?;
            }
            BindingKind::Texture => {
                let Some(view) = super::pipeline::view_of(set, slot.binding) else {
                    continue;
                };
                let Some(image) = state
                    .image_views
                    .get(&view)
                    .and_then(|view| state.images.get(&view.image))
                else {
                    continue;
                };
                let Some(texture) = image.texture.as_ref() else {
                    continue;
                };
                encoder
                    .set_vertex_texture(slot.slot, texture)
                    .map_err(|error| {
                        anyhow::anyhow!("Metal vertex texture {}: {error}", slot.slot)
                    })?;
                encoder
                    .set_fragment_texture(slot.slot, texture)
                    .map_err(|error| {
                        anyhow::anyhow!("Metal fragment texture {}: {error}", slot.slot)
                    })?;
            }
            BindingKind::Sampler => {
                // A separate sampler is recorded and validated; binding one
                // needs a `safe_metal::sampler::SamplerState`, which
                // `vkCreateSampler` does not build yet, so a shader that
                // declares one reads an unbound sampler.
                let _ = super::pipeline::sampler_of(set, slot.binding);
            }
        }
    }

    if !draw.bindings.push_constants.is_empty() {
        let bytes = &draw.bindings.push_constants;
        encoder
            .set_vertex_bytes(super::shader::PUSH_CONSTANT_SLOT, bytes)
            .map_err(|error| anyhow::anyhow!("Metal vertex push constants: {error}"))?;
        encoder
            .set_fragment_bytes(super::shader::PUSH_CONSTANT_SLOT, bytes)
            .map_err(|error| anyhow::anyhow!("Metal fragment push constants: {error}"))?;
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::panic, clippy::indexing_slicing)]
mod tests {
    use super::super::command::{
        Bindings, CommandBufferObject, RecordingState, RenderingAttachment, flatten,
    };
    use super::super::memory::{BufferObject, DeviceMemory, ImageObject, ImageView};
    use super::super::pipeline::PipelineObject;
    use super::*;

    /// A real SPIR-V module with a vertex and a fragment entry point.
    ///
    /// The vertex stage reads `pos` at `Location 0` and writes
    /// `gl_Position = vec4(pos, 0, 1)`; the fragment stage writes the
    /// push-constant block's `vec4` to `Location 0`. Hand-assembled words, so
    /// the shader under test is readable here and cannot be swapped for another
    /// one by accident.
    fn triangle_spirv() -> Vec<u8> {
        // Header: magic, SPIR-V 1.4, generator 0, id bound 29, schema 0.
        let mut words: Vec<u32> = vec![0x0723_0203, 0x0001_0400, 0, 29, 0];
        let emit = |words: &mut Vec<u32>, opcode: u32, operands: &[u32]| {
            let count = u32::try_from(operands.len()).expect("a short instruction") + 1;
            words.push((count << 16) | opcode);
            words.extend_from_slice(operands);
        };
        emit(&mut words, 17, &[1]); // OpCapability Shader
        emit(&mut words, 14, &[0, 1]); // OpMemoryModel Logical GLSL450
        // OpEntryPoint Vertex %15 "main" %17 %18
        emit(&mut words, 15, &[0, 15, 0x6E69_616D, 0, 17, 18]);
        // OpEntryPoint Fragment %16 "frag" %19 %20
        emit(&mut words, 15, &[4, 16, 0x6761_7266, 0, 19, 20]);
        emit(&mut words, 16, &[16, 7]); // OpExecutionMode %16 OriginUpperLeft
        emit(&mut words, 71, &[17, 30, 0]); // OpDecorate %17 Location 0
        emit(&mut words, 71, &[19, 30, 0]); // OpDecorate %19 Location 0
        emit(&mut words, 71, &[18, 11, 0]); // OpDecorate %18 BuiltIn Position
        emit(&mut words, 71, &[9, 2]); // OpDecorate %9 Block
        emit(&mut words, 72, &[9, 0, 35, 0]); // OpMemberDecorate %9 0 Offset 0
        emit(&mut words, 19, &[1]); // %1 = void
        emit(&mut words, 33, &[2, 1]); // %2 = fn void()
        emit(&mut words, 22, &[3, 32]); // %3 = float
        emit(&mut words, 23, &[4, 3, 2]); // %4 = vec2
        emit(&mut words, 23, &[5, 3, 4]); // %5 = vec4
        emit(&mut words, 21, &[6, 32, 0]); // %6 = uint
        emit(&mut words, 32, &[7, 1, 4]); // %7 = ptr Input vec2
        emit(&mut words, 32, &[8, 3, 5]); // %8 = ptr Output vec4
        emit(&mut words, 30, &[9, 5]); // %9 = struct { vec4 }
        emit(&mut words, 32, &[10, 9, 9]); // %10 = ptr PushConstant %9
        emit(&mut words, 32, &[11, 9, 5]); // %11 = ptr PushConstant vec4
        emit(&mut words, 43, &[6, 12, 0]); // %12 = uint 0
        emit(&mut words, 43, &[3, 13, 0]); // %13 = float 0.0
        emit(&mut words, 43, &[3, 14, 0x3F80_0000]); // %14 = float 1.0
        emit(&mut words, 59, &[7, 17, 1]); // %17 = Input %7
        emit(&mut words, 59, &[8, 18, 3]); // %18 = Output %8
        emit(&mut words, 59, &[8, 19, 3]); // %19 = Output %8
        emit(&mut words, 59, &[10, 20, 9]); // %20 = PushConstant %10
        // Vertex body.
        emit(&mut words, 54, &[1, 15, 0, 2]); // OpFunction %1 %15 None %2
        emit(&mut words, 248, &[21]); // OpLabel %21
        emit(&mut words, 61, &[4, 23, 17]); // %23 = load vec2
        emit(&mut words, 81, &[3, 24, 23, 0]); // %24 = %23.x
        emit(&mut words, 81, &[3, 25, 23, 1]); // %25 = %23.y
        emit(&mut words, 80, &[5, 26, 24, 25, 13, 14]); // %26 = vec4(x, y, 0, 1)
        emit(&mut words, 62, &[18, 26]); // store %26 to gl_Position
        emit(&mut words, 253, &[]); // OpReturn
        emit(&mut words, 56, &[]); // OpFunctionEnd
        // Fragment body.
        emit(&mut words, 54, &[1, 16, 0, 2]);
        emit(&mut words, 248, &[22]); // OpLabel %22
        emit(&mut words, 65, &[11, 28, 20, 12]); // %28 = &push.color
        emit(&mut words, 61, &[5, 27, 28]); // %27 = load vec4
        emit(&mut words, 62, &[19, 27]); // store %27 to out_color
        emit(&mut words, 253, &[]);
        emit(&mut words, 56, &[]);
        let mut bytes = Vec::with_capacity(words.len() * 4);
        for word in &words {
            bytes.extend_from_slice(&word.to_le_bytes());
        }
        bytes
    }

    /// The push-constant block the fragment stage writes out: `(0.25, 0.5,
    /// 0.75, 1)`, which unorm-decodes to `[64, 128, 191, 255]`.
    const PUSH_CONSTANTS: [u8; 16] = [
        0x00, 0x00, 0x80, 0x3E, 0x00, 0x00, 0x00, 0x3F, 0x00, 0x00, 0x40, 0x3F, 0x00, 0x00, 0x80,
        0x3F,
    ];

    /// A black clear with alpha 1, as the sixteen bytes of a `VkClearValue`.
    const BLACK: ClearValue = [
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80,
        0x3F,
    ];

    /// One draw's worth of state: a pipeline, a render target and its inputs.
    #[cfg(target_os = "macos")]
    struct Fixture {
        state: super::super::VulkanState,
        pipeline: u64,
        image: u64,
        view: u64,
        vertex_buffer: u64,
        index_buffer: u64,
        width: u32,
        height: u32,
    }

    /// Build everything a draw needs, or `None` on a host without a GPU.
    #[cfg(target_os = "macos")]
    fn fixture() -> Option<Fixture> {
        use safe_metal::texture::{
            PixelFormat, StorageMode, Texture, TextureDescriptor, TextureUsage,
        };

        let gpu = crate::gpu::shared_gpu()?;
        let device = gpu.device();
        let module = super::super::shader::build_shader_module(&triangle_spirv(), Some(device))
            .expect("the triangle module translates and compiles");

        let spec = GraphicsSpec {
            vertex: Some(StageSpec {
                module: 1,
                entry: "main".to_owned(),
            }),
            fragment: Some(StageSpec {
                module: 1,
                entry: "frag".to_owned(),
            }),
            bindings: vec![BindingSpec {
                binding: 0,
                stride: 8,
                input_rate: 0,
            }],
            attributes: vec![AttributeSpec {
                location: 0,
                binding: 0,
                format: 103,
                offset: 0,
            }],
            topology: 3,
            front_face: 1,
            sample_count: 1,
            color_attachment_count: 1,
            color_formats: vec![37],
            ..GraphicsSpec::default()
        };
        let mut modules = foldhash::HashMap::default();
        modules.insert(1_u64, module);
        let graphics = build(&spec, &modules, device).expect("the render pipeline builds");

        let mut state = super::super::VulkanState::default();
        let pipeline = state.next_id();
        state.pipelines.insert(
            pipeline,
            PipelineObject {
                layout: 0,
                shader: 1,
                entry_point: "main".to_owned(),
                kind: PipelineKind::Graphics,
                bindings: Vec::new(),
                has_push_constants: true,
                push_constant_size: 16,
                workgroup_size: [1, 1, 1],
                compute: None,
                graphics: Some(graphics),
            },
        );

        let (width, height) = (16_u32, 16_u32);
        let texture = Texture::new(
            device,
            &TextureDescriptor::new(width, height, PixelFormat::Rgba8Unorm)
                .with_storage_mode(StorageMode::Shared)
                .with_usage(TextureUsage::RENDER_TARGET | TextureUsage::SHADER_READ),
        )
        .expect("a render target");
        let image = state.next_id();
        state.images.insert(
            image,
            ImageObject {
                width,
                height,
                format: 37,
                mip_levels: 1,
                array_layers: 1,
                usage: 0x10,
                memory: 0,
                offset: 0,
                mirror: vec![0_u8; usize::try_from(width * height * 4).expect("a small target")],
                texture: Some(texture),
            },
        );
        let view = state.next_id();
        state.image_views.insert(
            view,
            ImageView {
                image,
                format: 37,
                view_type: 1,
            },
        );

        // Four vertices covering the whole target, and the six indices of the
        // two triangles through them.
        let vertices: Vec<u8> = [-1.0_f32, -1.0, 3.0, -1.0, -1.0, 3.0, 3.0, 3.0]
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect();
        let vertex_buffer = upload(&mut state, &gpu, &vertices);
        let indices: Vec<u8> = [0_u16, 1, 2, 1, 3, 2]
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect();
        let index_buffer = upload(&mut state, &gpu, &indices);

        Some(Fixture {
            state,
            pipeline,
            image,
            view,
            vertex_buffer,
            index_buffer,
            width,
            height,
        })
    }

    /// A GPU buffer holding `data`, and the `VkBuffer` that names it.
    #[cfg(target_os = "macos")]
    fn upload(
        state: &mut super::super::VulkanState,
        gpu: &crate::gpu::GpuDevice,
        data: &[u8],
    ) -> u64 {
        let size = u64::try_from(data.len()).expect("a short buffer");
        let mut memory = DeviceMemory::allocate(size, 0, Some(gpu)).expect("an allocation");
        assert!(
            memory.write_range(0, data),
            "the allocation takes the bytes"
        );
        let memory_handle = state.next_id();
        state.memories.insert(memory_handle, memory);
        let buffer = state.next_id();
        state.buffers.insert(
            buffer,
            BufferObject {
                size,
                usage: 0x80,
                memory: memory_handle,
                offset: 0,
            },
        );
        buffer
    }

    /// The state one draw is recorded with.
    #[cfg(target_os = "macos")]
    fn draw_state(fixture: &Fixture) -> DrawState {
        DrawState {
            bindings: Bindings {
                pipeline: fixture.pipeline,
                sets: Vec::new(),
                push_constants: PUSH_CONSTANTS.to_vec(),
            },
            vertex_buffers: vec![(0, fixture.vertex_buffer, 0)],
            index_buffer: Some((fixture.index_buffer, 0, 0)),
            viewport: None,
            scissor: None,
        }
    }

    /// The commands a scope that clears the target and draws `mode` records.
    #[cfg(target_os = "macos")]
    fn scope(fixture: &Fixture, mode: DrawMode) -> Vec<Recorded> {
        vec![
            Recorded::BeginPass {
                target: PassTarget::Dynamic {
                    colors: vec![RenderingAttachment {
                        view: fixture.view,
                        load: 1,
                        store: 0,
                        clear: BLACK,
                    }],
                    depth: None,
                    stencil: None,
                    area: (0, 0, fixture.width, fixture.height),
                },
            },
            Recorded::BindVertexBuffers {
                buffers: vec![(0, fixture.vertex_buffer, 0)],
            },
            Recorded::BindIndexBuffer {
                buffer: fixture.index_buffer,
                offset: 0,
                index_type: 0,
            },
            Recorded::Draw {
                state: draw_state(fixture),
                mode,
            },
            Recorded::EndPass,
        ]
    }

    /// The pass target of a recorded list is the scope's first command.
    #[cfg(target_os = "macos")]
    fn pass_target(commands: &[Recorded]) -> &PassTarget {
        match commands.first() {
            Some(Recorded::BeginPass { target }) => target,
            _ => panic!("the list does not open with a pass"),
        }
    }

    /// Replay `commands` on the GPU and read the target back as RGBA rows.
    #[cfg(target_os = "macos")]
    fn render(state: &super::super::VulkanState, image: u64, commands: &[Recorded]) -> Vec<u8> {
        let gpu = crate::gpu::shared_gpu().expect("a GPU");
        let command_buffer = gpu.queue().command_buffer().expect("a command buffer");
        let outcome = replay_pass(state, &command_buffer, pass_target(commands), commands)
            .expect("the pass replays");
        assert!(outcome.primitives > 0, "the scope drew nothing");
        let committed = command_buffer.commit();
        assert!(
            committed.wait_until_completed().is_terminal(),
            "the command buffer did not finish"
        );
        assert!(committed.error().is_none(), "{:?}", committed.error());

        let mut bytes = vec![0_u8; 16 * 16 * 4];
        let texture = state.images[&image]
            .texture
            .as_ref()
            .expect("the target has a texture");
        texture
            .get_bytes(0, 0, 0, 16, 16, &mut bytes, 64)
            .expect("the target reads back");
        bytes
    }

    /// One target texel as RGBA bytes.
    #[cfg(target_os = "macos")]
    fn pixel(bytes: &[u8], x: u32, y: u32) -> [u8; 4] {
        let start = usize::try_from((y * 16 + x) * 4).expect("in range");
        [
            bytes[start],
            bytes[start + 1],
            bytes[start + 2],
            bytes[start + 3],
        ]
    }

    /// The end-to-end path: SPIR-V vertex and fragment stages, a real Metal
    /// render pipeline, one draw, and pixels in the target.
    #[test]
    #[cfg(target_os = "macos")]
    fn a_spirv_triangle_draws_its_push_constant_colour() {
        let Some(fixture) = fixture() else {
            return;
        };
        let mode = DrawMode::Vertices {
            first_vertex: 0,
            vertex_count: 3,
            instance_count: 1,
            first_instance: 0,
        };
        let commands = scope(&fixture, mode);
        let bytes = render(&fixture.state, fixture.image, &commands);

        assert_eq!(
            pixel(&bytes, 8, 8),
            [64, 128, 191, 255],
            "the triangle must carry the push-constant colour"
        );
        // The triangle's vertices reach past every corner, so the whole target is
        // written: this is a rasterisation test, not a clear test.
        let lit = (0..16 * 16)
            .filter(|index| {
                let start = usize::try_from(*index * 4).expect("in range");
                bytes[start] != 0 || bytes[start + 1] != 0 || bytes[start + 2] != 0
            })
            .count();
        assert_eq!(
            lit,
            16 * 16,
            "every pixel must have been written by the draw"
        );
    }

    /// The indexed path assembles the same triangle from the index buffer.
    #[test]
    #[cfg(target_os = "macos")]
    fn an_indexed_draw_assembles_the_same_triangle() {
        let Some(fixture) = fixture() else {
            return;
        };
        let mode = DrawMode::Indices {
            first_index: 0,
            index_count: 6,
            vertex_offset: 0,
            instance_count: 1,
            first_instance: 0,
        };
        let commands = scope(&fixture, mode);
        let bytes = render(&fixture.state, fixture.image, &commands);
        assert_eq!(pixel(&bytes, 8, 8), [64, 128, 191, 255]);
    }

    /// A primary that executes a secondary is a splice: the secondary's draw
    /// runs inside the primary's scope.
    #[test]
    #[cfg(target_os = "macos")]
    fn a_secondary_command_buffer_draws_inside_the_primary_scope() {
        let Some(mut fixture) = fixture() else {
            return;
        };
        let mode = DrawMode::Vertices {
            first_vertex: 0,
            vertex_count: 3,
            instance_count: 1,
            first_instance: 0,
        };
        let mut scope_commands = scope(&fixture, mode);
        // The secondary owns the draw; the primary owns the scope around it.
        let draw = scope_commands.remove(3);

        let mut secondary = CommandBufferObject::new(1, 1);
        secondary.state = RecordingState::Executable;
        secondary.commands = vec![draw];
        let secondary_handle = 7;
        fixture
            .state
            .command_buffers
            .insert(secondary_handle, secondary);

        let mut primary = CommandBufferObject::new(1, 0);
        primary.state = RecordingState::Executable;
        primary.commands = scope_commands;
        primary.commands.insert(
            3,
            Recorded::ExecuteCommands {
                command_buffers: vec![secondary_handle],
            },
        );
        let primary_handle = 6;
        fixture
            .state
            .command_buffers
            .insert(primary_handle, primary);

        let commands = flatten(&fixture.state, &[primary_handle]);
        assert!(
            commands
                .iter()
                .any(|command| matches!(command, Recorded::Draw { .. })),
            "the secondary's draw must be spliced into the primary"
        );
        let bytes = render(&fixture.state, fixture.image, &commands);
        assert_eq!(pixel(&bytes, 8, 8), [64, 128, 191, 255]);
    }

    /// A statistics query counts the draws inside the scope, and an occlusion
    /// query counts the samples a draw covered.
    #[test]
    #[cfg(target_os = "macos")]
    fn a_query_scope_counts_the_draw_it_wraps() {
        let Some(fixture) = fixture() else {
            return;
        };
        let gpu = crate::gpu::shared_gpu().expect("a GPU");
        let mode = DrawMode::Vertices {
            first_vertex: 0,
            vertex_count: 3,
            instance_count: 1,
            first_instance: 0,
        };
        let mut commands = scope(&fixture, mode);
        // Open both queries, then run the draw, then close them in order.
        let draw = commands.remove(3);
        commands.insert(
            1,
            Recorded::BeginQuery {
                pool: 100,
                query: 0,
            },
        );
        commands.insert(
            2,
            Recorded::BeginQuery {
                pool: 101,
                query: 0,
            },
        );
        commands.insert(3, draw);
        commands.insert(
            4,
            Recorded::EndQuery {
                pool: 101,
                query: 0,
            },
        );
        commands.insert(
            5,
            Recorded::EndQuery {
                pool: 100,
                query: 0,
            },
        );

        let mut state = fixture.state;
        state.query_pools.insert(
            100,
            super::super::QueryPool {
                query_type: super::super::query::TYPE_PIPELINE_STATISTICS,
                count: 1,
                statistics: 0x7,
                results: vec![0; STATISTIC_COUNT],
                available: vec![false],
                buffer: None,
            },
        );
        let visibility = safe_metal::buffer::Buffer::new(
            gpu.device(),
            8,
            safe_metal::buffer::StorageMode::Shared,
        )
        .expect("a visibility buffer");
        state.query_pools.insert(
            101,
            super::super::QueryPool {
                query_type: super::super::query::TYPE_OCCLUSION,
                count: 1,
                statistics: 0,
                results: vec![0],
                available: vec![false],
                buffer: Some(visibility),
            },
        );

        let command_buffer = gpu.queue().command_buffer().expect("a command buffer");
        let outcome = replay_pass(&state, &command_buffer, pass_target(&commands), &commands)
            .expect("the pass replays");
        let committed = command_buffer.commit();
        assert!(committed.wait_until_completed().is_terminal());
        assert!(committed.error().is_none(), "{:?}", committed.error());
        super::super::query::resolve_submission(&mut state, &commands)
            .expect("the query results resolve");

        let statistics = outcome
            .statistics
            .iter()
            .find(|(pool, _, _)| *pool == 100)
            .map(|(_, _, counts)| *counts)
            .expect("the statistics query closed inside the scope");
        assert_eq!(statistics[0], 3, "three vertices were assembled");
        assert_eq!(statistics[1], 1, "they are one triangle");
        assert_eq!(statistics[2], 3, "the vertex stage ran three times");
        assert!(
            state.query_pools[&101].results[0] > 0,
            "the draw covered samples, so the occlusion count cannot be zero"
        );
    }
}
