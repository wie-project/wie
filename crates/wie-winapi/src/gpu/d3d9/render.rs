//! The D3D9 GPU renderer: pipelines, the GPU-side resource caches, and one
//! render pass per draw.
//!
//! # Shapes
//!
//! - **One pass per draw.** D3D9 state is per-draw, and `wgpu` bakes blend,
//!   depth, viewport and scissor into a pipeline or a pass; a pass per draw keeps
//!   each draw's state exactly its own without a state-tracked batch builder. The
//!   cost is a command buffer per draw on a path that is a correctness oracle
//!   before it is a fast path, and the alternative (batching consecutive draws
//!   with identical state) is a pure addition later.
//! - **A pipeline per state combination.** [`PipelineKey`] captures every branch
//!   the generated shader bakes in, so the cache is the shader cache too: no
//!   separate module map, and a state change is a hash lookup.
//! - **Guest buffers and textures are cached on the GPU by object**, keyed with
//!   the guest version their `Unlock` bumps ([`crate::d3d9::BufferRecord`],
//!   [`crate::d3d9::TextureRecord`]). A draw that reads an unchanged buffer pays
//!   a hash lookup; a draw after an `Unlock` re-uploads once and then caches.
//!   `Draw*UP` has no object behind it, so its bytes go through the transient
//!   growth buffer instead.
//!
//! # The depth texture
//!
//! The CPU renderer keeps depth in the bound `IDirect3DSurface9`'s texels; the
//! GPU path keeps one `Depth32Float` texture sized to the render target, created
//! with `1.0` (D3D9's initial value) and cleared by `Clear(D3DCLEAR_ZBUFFER)`.
//! A draw attaches it only when the CPU renderer would have depth at all — the
//! same "no depth surface bound means no depth stage" rule.

use std::collections::HashMap;
use std::sync::Arc;

use wgpu::util::DeviceExt;

use super::state::{
    DrawState, PipelineKey, SamplerState, ShaderConstants, Transform, address_wraps,
};
use super::wgsl::Programs;
use crate::d3d9_render::{
    D3DBLEND_DESTALPHA, D3DBLEND_DESTCOLOR, D3DBLEND_INVDESTCOLOR, D3DBLEND_INVSRCALPHA,
    D3DBLEND_INVSRCCOLOR, D3DBLEND_SRCALPHA, D3DBLEND_SRCCOLOR, D3DBLEND_ZERO,
    D3DBLENDOP_REVSUBTRACT, D3DBLENDOP_SUBTRACT, D3DCMP_EQUAL, D3DCMP_GREATER, D3DCMP_GREATEREQUAL,
    D3DCMP_LESS, D3DCMP_LESSEQUAL, D3DCMP_NEVER, D3DCMP_NOTEQUAL, D3DTEXF_LINEAR, FvfLayout,
};
use crate::d3d9_shader::PS_SAMPLER_COUNT;
use crate::gpu::{GpuDevice, RenderTarget};

/// The depth format the GPU path tests against.
///
/// `Depth32Float` is float-exact, which is what the CPU renderer's `f32` depth
/// buffer compares; a 24-bit format would quantise where the CPU does not.
const DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth32Float;

/// A depth attachment starts at D3D9's initial value (`1.0` = far).
const DEPTH_INITIAL: f32 = 1.0;

/// The size of the fixed-function prefix of the uniform block (see
/// `wgsl::UNIFORMS`): matrices, viewport-derived values, fog and the alpha
/// reference, up to the constant files.
const FF_UNIFORM_BYTES: u64 = 128;

/// The uniform block's size in bytes (see `wgsl::UNIFORMS`): the 128-byte
/// fixed-function prefix, then the constant files — `vs_c` 256×16, `ps_c`
/// 32×16, `vs_i` 4×16 and `vs_b` 4×16 (four booleans to a `vec4<u32>`).
const UNIFORM_BYTES: u64 = FF_UNIFORM_BYTES + 256 * 16 + 32 * 16 + 4 * 16 + 4 * 16;

/// Where the constant files start, in the uniform block's byte layout.
const VS_CONST_OFFSET: usize = FF_UNIFORM_BYTES as usize;
const PS_CONST_OFFSET: usize = VS_CONST_OFFSET + 256 * 16;
const VS_INT_OFFSET: usize = PS_CONST_OFFSET + 32 * 16;
const VS_BOOL_OFFSET: usize = VS_INT_OFFSET + 4 * 16;

/// Vertex-buffer allocation granularity for the transient growth buffers.
const TRANSIENT_MIN_BYTES: u64 = 64 * 1024;

/// How many cached pipelines/textures/samplers are kept before the caches are
/// dropped wholesale.
///
/// A bound rather than an LRU: the caches exist to make repeated draws cheap, and
/// a guest that sweeps thousands of distinct state combinations is better served
/// by recompiling than by an unbounded device-level leak.
const CACHE_LIMIT: usize = 256;

/// The vertex attribute layout of one draw: what the pipeline's
/// `VertexBufferLayout` says, and therefore part of the pipeline key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct VertexLayout {
    /// `SetStreamSource`/`Draw*UP` stride in bytes.
    pub stride: u32,
    /// `D3DFVF_XYZRHW` (a `Float32x4` position) or `D3DFVF_XYZ`
    /// (`Float32x3`).
    pub pre_transformed: bool,
    /// Byte offset of the `D3DFVF_DIFFUSE` color, or `None`.
    pub color_offset: Option<u32>,
    /// Byte offset of the first texture-coordinate set, or `None`.
    pub uv_offset: Option<u32>,
}

impl VertexLayout {
    /// The layout an FVF parse produces at `stride`.
    ///
    /// `parse_vertex` reads position, normal, diffuse, specular, then the texture
    /// coordinates, so the offsets follow from the four flags.
    #[must_use]
    pub(crate) fn from_fvf(layout: &FvfLayout, stride: u32) -> Self {
        let mut offset = layout.position_bytes;
        if layout.has_normal {
            offset = offset.saturating_add(12);
        }
        let color_offset = layout.has_diffuse.then_some(offset);
        if layout.has_diffuse {
            offset = offset.saturating_add(4);
        }
        if layout.has_specular {
            offset = offset.saturating_add(4);
        }
        let uv_offset = (layout.tex_coords > 0).then_some(offset);
        Self {
            stride,
            pre_transformed: layout.pre_transformed,
            color_offset,
            uv_offset,
        }
    }
}

/// Where a draw's vertex bytes live: a guest buffer object (cached) or a
/// per-draw blob (the `Draw*UP` forms).
#[derive(Debug, Clone, Copy)]
pub(crate) enum VertexSource<'a> {
    /// Guest bytes with no object behind them.
    Transient(&'a [u8]),
    /// A guest buffer object, cached on the GPU under `handle` and re-uploaded
    /// when `version` moves.
    Buffer {
        /// The buffer object's guest VA.
        handle: u64,
        /// The guest version the bytes were last unlocked at.
        version: u64,
        /// The buffer's whole byte range (indices are relative to it).
        bytes: &'a [u8],
    },
}

/// One mip level of a texture to upload.
#[derive(Debug, Clone, Copy)]
pub(crate) struct UploadLevel<'a> {
    /// Level width in texels.
    pub width: u32,
    /// Level height in texels.
    pub height: u32,
    /// Level texels in `0xAARRGGBB` order.
    pub pixels: &'a [u32],
}

/// A texture to sample: the guest object's identity, its version, and its mip
/// chain.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TextureUpload<'a> {
    /// The texture object's guest VA (the cache key).
    pub handle: u64,
    /// The guest version the texels were last unlocked at.
    pub version: u64,
    /// Levels 0.. in order; level 0 sizes the texture.
    pub levels: &'a [UploadLevel<'a>],
    /// The stage's sampling state.
    pub sampler: SamplerState,
}

/// One draw's GPU work.
pub(crate) struct DrawCall<'a> {
    /// The pipeline (and shader) key.
    pub key: PipelineKey,
    /// The bound vertex shader's translated WGSL body, when one is bound.
    pub vertex_body: Option<&'a str>,
    /// The bound pixel shader's translated WGSL body, when one is bound.
    pub pixel_body: Option<&'a str>,
    /// The constant registers a programmable draw uploads (`None` for a
    /// fixed-function draw, which leaves the constant files untouched).
    pub constants: Option<&'a ShaderConstants>,
    /// The draw's continuous state (uniforms).
    pub state: DrawState,
    /// The vertex attribute layout.
    pub layout: VertexLayout,
    /// The vertex bytes.
    pub vertex: VertexSource<'a>,
    /// Triangle-list index data, as absolute vertex indices into the vertex
    /// buffer.
    pub indices: &'a [u32],
    /// The stage textures, one per pixel-shader sampler slot (`s0..s3`). A slot
    /// with no bound texture samples the transparent-black placeholder, which is
    /// exactly the transparent black the CPU sampler returns for an unbound
    /// stage.
    pub textures: [Option<TextureUpload<'a>>; PS_SAMPLER_COUNT],
    /// The bound depth-stencil surface's guest VA (0 = none).
    ///
    /// The GPU keeps one depth texture per target, so a *different* bound
    /// surface has to start from D3D9's initial `1.0` instead of inheriting the
    /// previous surface's depth values.
    pub depth_surface: u64,
}

/// The bind-group cache key: the identity and version of every sampler slot's
/// texture, plus each slot's sampling state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct BindKey {
    /// `(texture handle, guest version)` per slot; `None` for a placeholder.
    textures: [Option<(u64, u64)>; PS_SAMPLER_COUNT],
    /// Each slot's sampling state (`placeholder` where unbound).
    samplers: [SamplerState; PS_SAMPLER_COUNT],
}

/// A cached depth texture sized to the render target.
struct DepthTexture {
    width: u32,
    height: u32,
    view: wgpu::TextureView,
}

/// A guest buffer object's GPU copy.
struct CachedVertexBuffer {
    buffer: wgpu::Buffer,
    /// The guest version this copy holds.
    version: u64,
    /// The byte length the copy holds.
    len: u64,
}

/// A guest texture object's GPU copy.
struct CachedTexture {
    view: wgpu::TextureView,
    /// The guest version this copy holds.
    version: u64,
}

/// The D3D9 GPU renderer: one per device, on the process-wide GPU device.
pub(crate) struct Renderer {
    device: Arc<GpuDevice>,
    bind_group_layout: wgpu::BindGroupLayout,
    pipeline_layout: wgpu::PipelineLayout,
    uniform: wgpu::Buffer,
    /// A 1×1 transparent-black texture, bound to every sampler slot the draw has
    /// no texture for: sampling it returns exactly the transparent black the CPU
    /// sampler returns for an unbound stage.
    placeholder: wgpu::TextureView,
    /// The bind group an untextured draw binds (built once with [`Self::white`]).
    untextured: wgpu::BindGroup,
    pipelines: HashMap<(PipelineKey, VertexLayout), wgpu::RenderPipeline>,
    samplers: HashMap<SamplerState, wgpu::Sampler>,
    textures: HashMap<u64, CachedTexture>,
    /// Bind groups keyed by the four sampler slots' textures and states.
    bind_groups: HashMap<BindKey, wgpu::BindGroup>,
    vertex_buffers: HashMap<u64, CachedVertexBuffer>,
    /// The growth buffer `Draw*UP`'s vertex bytes are written through.
    transient_vertex: wgpu::Buffer,
    /// The growth buffer every draw's index list is written through.
    transient_index: wgpu::Buffer,
    depth: Option<DepthTexture>,
    /// The depth-stencil surface the depth texture's contents belong to.
    depth_surface: u64,
}

impl std::fmt::Debug for Renderer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Renderer")
            .field("pipelines", &self.pipelines.len())
            .field("textures", &self.textures.len())
            .field("vertex_buffers", &self.vertex_buffers.len())
            .field("samplers", &self.samplers.len())
            .finish()
    }
}

impl Renderer {
    /// Build the renderer on `device`.
    pub(crate) fn new(device: Arc<GpuDevice>) -> Self {
        // Binding 0 is the uniform block, 1..=4 the `s0..s3` textures and 5..=8
        // their samplers — the layout `wgsl::UNIFORMS` declares.
        let mut entries = Vec::with_capacity(1 + PS_SAMPLER_COUNT.saturating_mul(2));
        entries.push(wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        });
        for slot in 0..PS_SAMPLER_COUNT {
            entries.push(wgpu::BindGroupLayoutEntry {
                binding: u32::try_from(slot).unwrap_or(0).saturating_add(1),
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            });
        }
        for slot in 0..PS_SAMPLER_COUNT {
            entries.push(wgpu::BindGroupLayoutEntry {
                binding: u32::try_from(PS_SAMPLER_COUNT.saturating_add(slot))
                    .unwrap_or(0)
                    .saturating_add(1),
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                count: None,
            });
        }
        let bind_group_layout =
            device
                .device()
                .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("wie d3d9 bind group layout"),
                    entries: &entries,
                });
        let pipeline_layout =
            device
                .device()
                .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("wie d3d9 pipeline layout"),
                    bind_group_layouts: &[Some(&bind_group_layout)],
                    immediate_size: 0,
                });
        let uniform = device.device().create_buffer(&wgpu::BufferDescriptor {
            label: Some("wie d3d9 uniforms"),
            size: UNIFORM_BYTES,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let placeholder = create_placeholder_texture(device.device(), device.queue());
        let placeholder_sampler = point_sampler(device.device());
        let placeholder_views = [&placeholder, &placeholder, &placeholder, &placeholder];
        let placeholder_samplers = [
            &placeholder_sampler,
            &placeholder_sampler,
            &placeholder_sampler,
            &placeholder_sampler,
        ];
        let untextured = create_bind_group(
            device.device(),
            &bind_group_layout,
            &uniform,
            &placeholder_views,
            &placeholder_samplers,
        );
        let transient_vertex = create_transient(device.device(), "vertex", TRANSIENT_MIN_BYTES);
        let transient_index = create_transient(device.device(), "index", TRANSIENT_MIN_BYTES);
        Self {
            device,
            bind_group_layout,
            pipeline_layout,
            uniform,
            placeholder,
            untextured,
            pipelines: HashMap::new(),
            samplers: HashMap::new(),
            textures: HashMap::new(),
            bind_groups: HashMap::new(),
            vertex_buffers: HashMap::new(),
            transient_vertex,
            transient_index,
            depth: None,
            depth_surface: 0,
        }
    }

    /// Clear the depth attachment (D3D9's `Clear(D3DCLEAR_ZBUFFER)`).
    ///
    /// The pass has no colour attachment: clearing depth must not disturb the
    /// colour target, which is what a guest clearing depth mid-frame relies on.
    pub(crate) fn clear_depth(&mut self, target: &RenderTarget, value: f32) {
        let view = self.depth_view(target.width(), target.height()).clone();
        let mut encoder =
            self.device
                .device()
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("wie d3d9 depth clear"),
                });
        {
            let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("wie d3d9 depth clear pass"),
                color_attachments: &[],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &view,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(value),
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: None,
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
        }
        self.device.queue().submit(Some(encoder.finish()));
    }

    /// Draw `call` into `target`.
    ///
    /// # Errors
    ///
    /// The draw has no geometry, or the target is smaller than the viewport it
    /// would need. Both mean "nothing to draw", never a partial frame: the caller
    /// keeps the target's previous contents.
    pub(crate) fn draw(
        &mut self,
        target: &RenderTarget,
        call: &DrawCall<'_>,
    ) -> Result<(), &'static str> {
        if call.indices.is_empty() {
            return Ok(());
        }
        let (target_width, target_height) = (target.width(), target.height());
        let vertex_buffer = self.vertex_buffer(call.vertex)?;
        let index_buffer = self.index_buffer(call.indices)?;
        let uniforms = uniform_bytes(&call.state, call.constants);
        self.device
            .queue()
            .write_buffer(&self.uniform, 0, &uniforms);
        let bind_group = self.bind_group(call.textures)?;
        let programs = Programs {
            vertex: call.vertex_body,
            pixel: call.pixel_body,
        };
        let pipeline = self.pipeline(&call.key, &call.layout, &programs)?.clone();
        let depth = if call.state.depth.test || call.state.depth.write {
            let view = self.depth_view(target_width, target_height).clone();
            if self.depth_surface != call.depth_surface {
                // A different surface: D3D9 hands the guest a buffer at its
                // initial value, not at the previous surface's depths.
                self.depth_surface = call.depth_surface;
                self.clear_depth(target, DEPTH_INITIAL);
            }
            Some(view)
        } else {
            None
        };
        let (viewport, depth_range) = viewport_for(&call.state, target_width, target_height);
        let Some(scissor) = scissor_for(&call.state, target_width, target_height) else {
            return Ok(());
        };

        let mut encoder =
            self.device
                .device()
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("wie d3d9 draw"),
                });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("wie d3d9 draw pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target.view(),
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: depth.as_ref().map(|view| {
                    wgpu::RenderPassDepthStencilAttachment {
                        view,
                        // The depth value persists across draws; only
                        // `Clear(D3DCLEAR_ZBUFFER)` writes a load-op clear.
                        depth_ops: Some(wgpu::Operations {
                            load: wgpu::LoadOp::Load,
                            store: wgpu::StoreOp::Store,
                        }),
                        stencil_ops: None,
                    }
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&pipeline);
            pass.set_viewport(
                viewport.0,
                viewport.1,
                viewport.2,
                viewport.3,
                depth_range.0,
                depth_range.1,
            );
            pass.set_scissor_rect(scissor.0, scissor.1, scissor.2, scissor.3);
            pass.set_bind_group(0, Some(&bind_group), &[]);
            pass.set_vertex_buffer(0, vertex_buffer.slice(..));
            pass.set_index_buffer(index_buffer.slice(..), wgpu::IndexFormat::Uint32);
            let count = u32::try_from(call.indices.len()).unwrap_or(u32::MAX);
            pass.draw_indexed(0..count, 0, 0..1);
        }
        self.device.queue().submit(Some(encoder.finish()));
        target.mark_rendered();
        Ok(())
    }

    /// The GPU vertex buffer for a draw, uploading on a version or size change.
    fn vertex_buffer(&mut self, source: VertexSource<'_>) -> Result<wgpu::Buffer, &'static str> {
        let (bytes, key) = match source {
            VertexSource::Transient(bytes) => {
                return Ok(self.upload_transient_vertex(bytes));
            }
            VertexSource::Buffer {
                handle,
                version,
                bytes,
            } => (bytes, (handle, version)),
        };
        let len = u64::try_from(bytes.len()).map_err(|_| "vertex buffer is too large")?;
        if let Some(cached) = self.vertex_buffers.get(&key.0)
            && cached.version == key.1
            && cached.len == len
        {
            return Ok(cached.buffer.clone());
        }
        let device = self.device.device();
        let buffer = match self.vertex_buffers.get(&key.0) {
            Some(cached) if cached.buffer.size() >= len => {
                self.device.queue().write_buffer(&cached.buffer, 0, bytes);
                cached.buffer.clone()
            }
            _ => device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("wie d3d9 vertex buffer"),
                contents: bytes,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            }),
        };
        if self.vertex_buffers.len() >= CACHE_LIMIT {
            self.vertex_buffers.clear();
            self.bind_groups.clear();
        }
        self.vertex_buffers.insert(
            key.0,
            CachedVertexBuffer {
                buffer: buffer.clone(),
                version: key.1,
                len,
            },
        );
        Ok(buffer)
    }

    /// Write per-draw vertex bytes through the transient growth buffer.
    fn upload_transient_vertex(&mut self, bytes: &[u8]) -> wgpu::Buffer {
        let needed = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if self.transient_vertex.size() < needed {
            self.transient_vertex = create_transient(
                self.device.device(),
                "vertex",
                needed.max(TRANSIENT_MIN_BYTES).next_power_of_two(),
            );
        }
        self.device
            .queue()
            .write_buffer(&self.transient_vertex, 0, bytes);
        self.transient_vertex.clone()
    }

    /// Write per-draw index data through the transient growth buffer.
    fn index_buffer(&mut self, indices: &[u32]) -> Result<wgpu::Buffer, &'static str> {
        let mut bytes = Vec::with_capacity(indices.len().saturating_mul(4));
        for index in indices {
            bytes.extend_from_slice(&index.to_ne_bytes());
        }
        let needed = u64::try_from(bytes.len()).map_err(|_| "index buffer is too large")?;
        if self.transient_index.size() < needed {
            self.transient_index = create_transient(
                self.device.device(),
                "index",
                needed.max(TRANSIENT_MIN_BYTES).next_power_of_two(),
            );
        }
        self.device
            .queue()
            .write_buffer(&self.transient_index, 0, &bytes);
        Ok(self.transient_index.clone())
    }

    /// The bind group for a draw's `s0..s3` textures, with the placeholder bound
    /// to every slot the draw has no texture for.
    fn bind_group(
        &mut self,
        textures: [Option<TextureUpload<'_>>; PS_SAMPLER_COUNT],
    ) -> Result<wgpu::BindGroup, &'static str> {
        if textures.iter().all(Option::is_none) {
            return Ok(self.untextured.clone());
        }
        let mut key = BindKey {
            textures: [None; PS_SAMPLER_COUNT],
            samplers: [SamplerState::placeholder(); PS_SAMPLER_COUNT],
        };
        let mut views: Vec<wgpu::TextureView> = Vec::with_capacity(PS_SAMPLER_COUNT);
        for _ in 0..PS_SAMPLER_COUNT {
            views.push(self.placeholder.clone());
        }
        for (slot, texture) in textures.iter().enumerate() {
            let Some(texture) = texture else {
                continue;
            };
            let view = self.upload_texture(*texture)?;
            if let Some(item) = views.get_mut(slot) {
                *item = view;
            }
            if let Some(item) = key.textures.get_mut(slot) {
                *item = Some((texture.handle, texture.version));
            }
        }
        let mut samplers: Vec<wgpu::Sampler> = Vec::with_capacity(PS_SAMPLER_COUNT);
        for (slot, texture) in textures.iter().enumerate() {
            let state = texture.map_or_else(SamplerState::placeholder, |texture| texture.sampler);
            if let Some(item) = key.samplers.get_mut(slot) {
                *item = state;
            }
            samplers.push(self.sampler(state));
        }
        if let Some(group) = self.bind_groups.get(&key) {
            return Ok(group.clone());
        }
        let views: Vec<&wgpu::TextureView> = views.iter().collect();
        let samplers: Vec<&wgpu::Sampler> = samplers.iter().collect();
        let group = create_bind_group(
            self.device.device(),
            &self.bind_group_layout,
            &self.uniform,
            &views,
            &samplers,
        );
        if self.bind_groups.len() >= CACHE_LIMIT {
            self.bind_groups.clear();
        }
        self.bind_groups.insert(key, group.clone());
        Ok(group)
    }

    /// The GPU texture for a guest texture object, uploading on a version change.
    fn upload_texture(
        &mut self,
        texture: TextureUpload<'_>,
    ) -> Result<wgpu::TextureView, &'static str> {
        if let Some(cached) = self.textures.get(&texture.handle)
            && cached.version == texture.version
        {
            return Ok(cached.view.clone());
        }
        let level0 = texture.levels.first().ok_or("texture has no levels")?;
        if level0.width == 0 || level0.height == 0 {
            return Err("texture has no area");
        }
        let limit = self.device.max_texture_dimension_2d();
        if level0.width > limit || level0.height > limit {
            return Err("texture exceeds the device limit");
        }
        let level_count = u32::try_from(texture.levels.len()).unwrap_or(1).max(1);
        let gpu = self
            .device
            .device()
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("wie d3d9 stage texture"),
                size: wgpu::Extent3d {
                    width: level0.width,
                    height: level0.height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: level_count,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                // A guest texel is `0xAARRGGBB`, whose little-endian bytes are
                // `B,G,R,A` — exactly what `Bgra8Unorm` samples as (r,g,b,a), the same
                // encoding the render target uses.
                format: crate::gpu::TARGET_FORMAT,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
        for (level, upload) in texture.levels.iter().enumerate() {
            if upload.width == 0 || upload.height == 0 {
                continue;
            }
            let mut bytes = Vec::with_capacity(upload.pixels.len().saturating_mul(4));
            for pixel in upload.pixels {
                bytes.extend_from_slice(&pixel.to_ne_bytes());
            }
            self.device.queue().write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &gpu,
                    mip_level: u32::try_from(level).unwrap_or(0),
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                &bytes,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(upload.width.saturating_mul(4)),
                    rows_per_image: Some(upload.height),
                },
                wgpu::Extent3d {
                    width: upload.width,
                    height: upload.height,
                    depth_or_array_layers: 1,
                },
            );
        }
        let view = gpu.create_view(&wgpu::TextureViewDescriptor::default());
        if self.textures.len() >= CACHE_LIMIT {
            self.textures.clear();
            self.bind_groups.clear();
        }
        self.textures.insert(
            texture.handle,
            CachedTexture {
                view: view.clone(),
                version: texture.version,
            },
        );
        // This object's old bind groups referenced the previous view.
        let handle = texture.handle;
        self.bind_groups.retain(|key, _| {
            !key.textures
                .iter()
                .flatten()
                .any(|(bound, _)| *bound == handle)
        });
        Ok(view)
    }

    /// The sampler for one stage's sampling state.
    fn sampler(&mut self, key: SamplerState) -> wgpu::Sampler {
        if let Some(sampler) = self.samplers.get(&key) {
            return sampler.clone();
        }
        let address = |mode: u32| {
            if address_wraps(mode) {
                wgpu::AddressMode::Repeat
            } else {
                wgpu::AddressMode::ClampToEdge
            }
        };
        let filter = |mode: u32| {
            if mode == D3DTEXF_LINEAR {
                wgpu::FilterMode::Linear
            } else {
                wgpu::FilterMode::Nearest
            }
        };
        let mip = if key.mip_filter == D3DTEXF_LINEAR {
            wgpu::MipmapFilterMode::Linear
        } else {
            wgpu::MipmapFilterMode::Nearest
        };
        let sampler = self
            .device
            .device()
            .create_sampler(&wgpu::SamplerDescriptor {
                label: Some("wie d3d9 stage sampler"),
                address_mode_u: address(key.address_u),
                address_mode_v: address(key.address_v),
                address_mode_w: wgpu::AddressMode::ClampToEdge,
                mag_filter: filter(key.mag_filter),
                min_filter: filter(key.min_filter),
                mipmap_filter: mip,
                // The CPU renderer clamps the LOD into the chain it has; the
                // sampler does the same rather than sampling a missing level.
                lod_min_clamp: 0.0,
                lod_max_clamp: 32.0,
                compare: None,
                anisotropy_clamp: 1,
                border_color: None,
            });
        if self.samplers.len() >= CACHE_LIMIT {
            self.samplers.clear();
        }
        self.samplers.insert(key, sampler.clone());
        sampler
    }

    /// The depth view sized to `width`×`height`, (re)creating and initialising it
    /// when the size changes.
    fn depth_view(&mut self, width: u32, height: u32) -> &wgpu::TextureView {
        let matches = self
            .depth
            .as_ref()
            .is_some_and(|depth| depth.width == width && depth.height == height);
        if !matches {
            let texture = self
                .device
                .device()
                .create_texture(&wgpu::TextureDescriptor {
                    label: Some("wie d3d9 depth"),
                    size: wgpu::Extent3d {
                        width: width.max(1),
                        height: height.max(1),
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: DEPTH_FORMAT,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                    view_formats: &[],
                });
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            let mut encoder =
                self.device
                    .device()
                    .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                        label: Some("wie d3d9 depth init"),
                    });
            {
                let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("wie d3d9 depth init pass"),
                    color_attachments: &[],
                    depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                        view: &view,
                        depth_ops: Some(wgpu::Operations {
                            load: wgpu::LoadOp::Clear(DEPTH_INITIAL),
                            store: wgpu::StoreOp::Store,
                        }),
                        stencil_ops: None,
                    }),
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
            }
            self.device.queue().submit(Some(encoder.finish()));
            self.depth = Some(DepthTexture {
                width,
                height,
                view,
            });
        }
        match self.depth.as_ref() {
            Some(depth) => &depth.view,
            // A freshly created depth texture is always present.
            None => &self.placeholder,
        }
    }

    /// The pipeline for `key` at `layout`, compiled on first use.
    fn pipeline(
        &mut self,
        key: &PipelineKey,
        layout: &VertexLayout,
        programs: &Programs<'_>,
    ) -> Result<&wgpu::RenderPipeline, &'static str> {
        let cache_key = (*key, *layout);
        if !self.pipelines.contains_key(&cache_key) {
            let pipeline = self.create_pipeline(key, layout, programs)?;
            if self.pipelines.len() >= CACHE_LIMIT {
                self.pipelines.clear();
            }
            self.pipelines.insert(cache_key, pipeline);
        }
        self.pipelines
            .get(&cache_key)
            .ok_or("pipeline cache lost the entry it just built")
    }

    /// Compile one pipeline: the generated shader, the vertex layout, and the
    /// fixed-function state the key stands for.
    fn create_pipeline(
        &self,
        key: &PipelineKey,
        layout: &VertexLayout,
        programs: &Programs<'_>,
    ) -> Result<wgpu::RenderPipeline, &'static str> {
        let source = super::wgsl::source(key, layout, programs);
        let device = self.device.device();
        // wgpu turns a bad module into a validation error, which the device-level
        // handler logs; the pipeline then fails to compile and the draw reports
        // "no pipeline" instead of rendering garbage.
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("wie d3d9 fixed-function shader"),
            source: wgpu::ShaderSource::Wgsl(source.into()),
        });
        let mut attributes = vec![wgpu::VertexAttribute {
            format: if layout.pre_transformed {
                wgpu::VertexFormat::Float32x4
            } else {
                wgpu::VertexFormat::Float32x3
            },
            offset: 0,
            shader_location: 0,
        }];
        if let Some(offset) = layout.color_offset {
            attributes.push(wgpu::VertexAttribute {
                // A guest `D3DCOLOR` is `0xAARRGGBB`, whose bytes are `B,G,R,A`.
                format: wgpu::VertexFormat::Unorm8x4Bgra,
                offset: u64::from(offset),
                shader_location: 1,
            });
        }
        if let Some(offset) = layout.uv_offset {
            attributes.push(wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x2,
                offset: u64::from(offset),
                shader_location: 2,
            });
        }
        let buffers = [Some(wgpu::VertexBufferLayout {
            array_stride: u64::from(layout.stride),
            step_mode: wgpu::VertexStepMode::Vertex,
            attributes: &attributes,
        })];
        let targets = [Some(wgpu::ColorTargetState {
            format: crate::gpu::TARGET_FORMAT,
            blend: key.blend.map(blend_state),
            // The target stays 0RGB like the CPU backbuffer: the fragment alpha
            // feeds blending, it is never stored.
            write_mask: wgpu::ColorWrites::COLOR,
        })];
        Ok(
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("wie d3d9 pipeline"),
                layout: Some(&self.pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &module,
                    entry_point: Some("vs_main"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    buffers: &buffers,
                },
                // D3D9's own fill rules: no culling (the CPU renderer normalises
                // winding instead of discarding), polygons filled, and depth clamped
                // to the clip volume exactly as D3D9 does.
                primitive: wgpu::PrimitiveState {
                    topology: wgpu::PrimitiveTopology::TriangleList,
                    strip_index_format: None,
                    front_face: wgpu::FrontFace::Ccw,
                    cull_mode: None,
                    unclipped_depth: false,
                    polygon_mode: wgpu::PolygonMode::Fill,
                    conservative: false,
                },
                // A pipeline's depth state must match its pass exactly: present when
                // the pass attaches depth, absent when it does not.
                depth_stencil: (key.depth_test || key.depth_write).then_some(
                    wgpu::DepthStencilState {
                        format: DEPTH_FORMAT,
                        depth_write_enabled: Some(key.depth_write),
                        depth_compare: Some(if key.depth_test {
                            compare_function(key.depth_func)
                        } else {
                            // `D3DZB_USEW`: write without testing.
                            wgpu::CompareFunction::Always
                        }),
                        stencil: wgpu::StencilState::default(),
                        bias: wgpu::DepthBiasState::default(),
                    },
                ),
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &module,
                    entry_point: Some("fs_main"),
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                    targets: &targets,
                }),
                multiview_mask: None,
                cache: None,
            }),
        )
    }
}

/// The `BlendState` for a key's D3D9 factors.
///
/// `DESTALPHA`/`INVDESTALPHA` become `ZERO`/`ONE`: the CPU backbuffer has no
/// alpha channel, so its blend stage resolves those two factors to 0 and 255
/// (`blend::blend_factor`). The target's alpha is never written, so reading it
/// would be just as constant — mapping it keeps the factors' meaning identical on
/// both paths.
fn blend_state(blend: super::state::BlendState) -> wgpu::BlendState {
    let component = wgpu::BlendComponent {
        src_factor: blend_factor(blend.src),
        dst_factor: blend_factor(blend.dst),
        operation: blend_operation(blend.op),
    };
    wgpu::BlendState {
        color: component,
        alpha: component,
    }
}

/// One `D3DBLEND_*` factor as a `wgpu::BlendFactor`.
fn blend_factor(factor: u32) -> wgpu::BlendFactor {
    match factor {
        D3DBLEND_ZERO | D3DBLEND_DESTALPHA => wgpu::BlendFactor::Zero,
        D3DBLEND_SRCCOLOR => wgpu::BlendFactor::Src,
        D3DBLEND_INVSRCCOLOR => wgpu::BlendFactor::OneMinusSrc,
        D3DBLEND_SRCALPHA => wgpu::BlendFactor::SrcAlpha,
        D3DBLEND_INVSRCALPHA => wgpu::BlendFactor::OneMinusSrcAlpha,
        D3DBLEND_DESTCOLOR => wgpu::BlendFactor::Dst,
        D3DBLEND_INVDESTCOLOR => wgpu::BlendFactor::OneMinusDst,
        // D3DBLEND_ONE, D3DBLEND_INVDESTALPHA and every folded unknown factor.
        _ => wgpu::BlendFactor::One,
    }
}

/// One `D3DBLENDOP_*` as a `wgpu::BlendOperation`.
fn blend_operation(op: u32) -> wgpu::BlendOperation {
    match op {
        D3DBLENDOP_SUBTRACT => wgpu::BlendOperation::Subtract,
        D3DBLENDOP_REVSUBTRACT => wgpu::BlendOperation::ReverseSubtract,
        // `D3DBLENDOP_ADD` and the folded unknown ops.
        _ => wgpu::BlendOperation::Add,
    }
}

/// One `D3DCMP_*` as a `wgpu::CompareFunction`.
fn compare_function(func: u32) -> wgpu::CompareFunction {
    match func {
        D3DCMP_NEVER => wgpu::CompareFunction::Never,
        D3DCMP_LESS => wgpu::CompareFunction::Less,
        D3DCMP_EQUAL => wgpu::CompareFunction::Equal,
        D3DCMP_LESSEQUAL => wgpu::CompareFunction::LessEqual,
        D3DCMP_GREATER => wgpu::CompareFunction::Greater,
        D3DCMP_NOTEQUAL => wgpu::CompareFunction::NotEqual,
        D3DCMP_GREATEREQUAL => wgpu::CompareFunction::GreaterEqual,
        // D3DCMP_ALWAYS and every folded unknown function.
        _ => wgpu::CompareFunction::Always,
    }
}

/// The viewport and depth range for a draw.
///
/// `XYZRHW` uses the whole target with a `0..1` depth range because its shader
/// emits NDC itself (the CPU predicate: pixels in, pixels out). A transformed
/// draw uses `D3DVIEWPORT9`, clamped to the target — a viewport outside the
/// attachment is a wgpu validation error, and D3D9 requires one inside it.
#[must_use]
fn viewport_for(state: &DrawState, width: u32, height: u32) -> ((f32, f32, f32, f32), (f32, f32)) {
    if matches!(state.transform, Transform::PreTransformed) {
        let width_f = width as f32;
        let height_f = height as f32;
        return ((0.0, 0.0, width_f, height_f), (0.0, 1.0));
    }
    let viewport = state.viewport;
    let x = viewport.x.min(width);
    let y = viewport.y.min(height);
    let w = viewport.width.min(width.saturating_sub(x)).max(1);
    let h = viewport.height.min(height.saturating_sub(y)).max(1);
    // WebGPU validates the depth range to `[0, 1]`; D3D9 does not.
    (
        (x as f32, y as f32, w as f32, h as f32),
        (
            viewport.min_z.clamp(0.0, 1.0),
            viewport.max_z.clamp(0.0, 1.0),
        ),
    )
}

/// The scissor rect for a draw: the `SetScissorRect` rect clipped to the target,
/// or the whole target when the test is off.
///
/// `None` means the rect clips to nothing, so the draw has no pixels to produce
/// and must be skipped (a zero-area scissor is not a portable scissor rect).
#[must_use]
fn scissor_for(state: &DrawState, width: u32, height: u32) -> Option<(u32, u32, u32, u32)> {
    let Some(rect) = state.scissor else {
        return Some((0, 0, width.max(1), height.max(1)));
    };
    let width_i = i32::try_from(width).unwrap_or(i32::MAX);
    let height_i = i32::try_from(height).unwrap_or(i32::MAX);
    let left = rect.left.max(0).min(width_i);
    let top = rect.top.max(0).min(height_i);
    let right = rect.right.max(0).min(width_i);
    let bottom = rect.bottom.max(0).min(height_i);
    if right <= left || bottom <= top {
        return None;
    }
    let w = u32::try_from(right.saturating_sub(left)).unwrap_or(0);
    let h = u32::try_from(bottom.saturating_sub(top)).unwrap_or(0);
    Some((
        u32::try_from(left).unwrap_or(0),
        u32::try_from(top).unwrap_or(0),
        w,
        h,
    ))
}

/// The `wgpu::Color` for a 0RGB fog color (`D3DCOLOR_RGB_MASK` applied).
#[must_use]
fn fog_color_value(color: u32) -> [f32; 4] {
    let channel = |shift: u32| {
        let byte = (color >> shift) & 0xFF;
        byte as f32 / 255.0
    };
    [channel(16), channel(8), channel(0), 1.0]
}

/// The uniform block's bytes for one draw (layout: `wgsl::UNIFORMS`).
///
/// A fixed-function draw writes only the 128-byte prefix; a programmable one
/// writes the constant files too, so the whole block is rewritten.
#[must_use]
fn uniform_bytes(state: &DrawState, constants: Option<&ShaderConstants>) -> Vec<u8> {
    let size = if constants.is_some() {
        UNIFORM_BYTES as usize
    } else {
        FF_UNIFORM_BYTES as usize
    };
    let mut bytes = vec![0_u8; size];
    let matrix = match state.transform {
        Transform::WorldViewProjection(matrix) => matrix,
        // The pre-transformed shader never reads it; zero keeps a NaN/garbage
        // matrix out of the buffer.
        Transform::PreTransformed => [0.0; 16],
    };
    for (index, value) in matrix.iter().enumerate() {
        put_f32(&mut bytes, index * 4, *value);
    }
    put_f32(&mut bytes, 64, state.target.0 as f32);
    put_f32(&mut bytes, 68, state.target.1 as f32);
    put_f32(&mut bytes, 72, state.viewport.min_z);
    put_f32(&mut bytes, 76, state.viewport.max_z);
    let fog = fog_color_value(state.fog_params.color);
    for (index, value) in fog.iter().enumerate() {
        put_f32(&mut bytes, 80 + index * 4, *value);
    }
    put_f32(&mut bytes, 96, state.fog_params.start);
    put_f32(&mut bytes, 100, state.fog_params.end);
    put_f32(&mut bytes, 104, state.fog_params.density);
    let reference = match state.alpha_test {
        Some(test) => f32::from(test.reference),
        None => 0.0,
    };
    put_f32(&mut bytes, 112, reference);
    if let Some(constants) = constants {
        for (slot, value) in constants.vertex.iter().enumerate() {
            for (channel, component) in value.iter().enumerate() {
                put_f32(
                    &mut bytes,
                    VS_CONST_OFFSET + slot * 16 + channel * 4,
                    *component,
                );
            }
        }
        for (slot, value) in constants.pixel.iter().enumerate() {
            for (channel, component) in value.iter().enumerate() {
                put_f32(
                    &mut bytes,
                    PS_CONST_OFFSET + slot * 16 + channel * 4,
                    *component,
                );
            }
        }
        for (slot, value) in constants.ints.iter().enumerate() {
            for (channel, component) in value.iter().enumerate() {
                put_i32(
                    &mut bytes,
                    VS_INT_OFFSET + slot * 16 + channel * 4,
                    *component,
                );
            }
        }
        for (slot, value) in constants.bools.iter().enumerate() {
            // Four booleans per `vec4<u32>`, one lane each.
            put_u32(
                &mut bytes,
                VS_BOOL_OFFSET + (slot / 4) * 16 + (slot % 4) * 4,
                u32::from(*value),
            );
        }
    }
    bytes
}

/// Write one little-endian `f32` at `offset` (an out-of-range offset is ignored —
/// the block's size is a compile-time constant).
fn put_f32(bytes: &mut [u8], offset: usize, value: f32) {
    put_bytes(bytes, offset, &value.to_ne_bytes());
}

/// Write one little-endian `i32` at `offset`.
fn put_i32(bytes: &mut [u8], offset: usize, value: i32) {
    put_bytes(bytes, offset, &value.to_ne_bytes());
}

/// Write one little-endian `u32` at `offset`.
fn put_u32(bytes: &mut [u8], offset: usize, value: u32) {
    put_bytes(bytes, offset, &value.to_ne_bytes());
}

fn put_bytes(bytes: &mut [u8], offset: usize, value: &[u8]) {
    let end = offset.saturating_add(value.len());
    if let Some(slot) = bytes.get_mut(offset..end) {
        slot.copy_from_slice(value);
    }
}

/// The bind group for one texture view and sampler (plus the shared uniform
/// buffer, whose contents are rewritten per draw).
fn create_bind_group(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    uniform: &wgpu::Buffer,
    views: &[&wgpu::TextureView],
    samplers: &[&wgpu::Sampler],
) -> wgpu::BindGroup {
    let mut entries = Vec::with_capacity(1 + views.len() + samplers.len());
    entries.push(wgpu::BindGroupEntry {
        binding: 0,
        resource: uniform.as_entire_binding(),
    });
    for (slot, view) in views.iter().enumerate() {
        entries.push(wgpu::BindGroupEntry {
            binding: u32::try_from(slot).unwrap_or(0).saturating_add(1),
            resource: wgpu::BindingResource::TextureView(view),
        });
    }
    for (slot, sampler) in samplers.iter().enumerate() {
        entries.push(wgpu::BindGroupEntry {
            binding: u32::try_from(views.len().saturating_add(slot))
                .unwrap_or(0)
                .saturating_add(1),
            resource: wgpu::BindingResource::Sampler(sampler),
        });
    }
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("wie d3d9 bind group"),
        layout,
        entries: &entries,
    })
}

/// The sampler the placeholder binds (`WRAP`, point, no mips — the D3D9 stage-0
/// defaults). A shader that samples an unbound slot reads the transparent black
/// texel whatever the filter, which is the CPU sampler's unbound-stage value.
fn point_sampler(device: &wgpu::Device) -> wgpu::Sampler {
    device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some("wie d3d9 placeholder sampler"),
        address_mode_u: wgpu::AddressMode::Repeat,
        address_mode_v: wgpu::AddressMode::Repeat,
        address_mode_w: wgpu::AddressMode::ClampToEdge,
        mag_filter: wgpu::FilterMode::Nearest,
        min_filter: wgpu::FilterMode::Nearest,
        mipmap_filter: wgpu::MipmapFilterMode::Nearest,
        ..wgpu::SamplerDescriptor::default()
    })
}

/// A growth buffer for per-draw uploads.
fn create_transient(device: &wgpu::Device, what: &str, size: u64) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(what),
        size: size.max(4),
        usage: wgpu::BufferUsages::VERTEX
            | wgpu::BufferUsages::INDEX
            | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

/// The 1×1 transparent-black placeholder an unbound sampler slot binds.
fn create_placeholder_texture(device: &wgpu::Device, queue: &wgpu::Queue) -> wgpu::TextureView {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("wie d3d9 untextured placeholder"),
        size: wgpu::Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: crate::gpu::TARGET_FORMAT,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        &[0x00_u8, 0x00, 0x00, 0x00],
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(4),
            rows_per_image: Some(1),
        },
        wgpu::Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        },
    );
    texture.create_view(&wgpu::TextureViewDescriptor::default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::d3d9_render::{
        D3DBLEND_INVDESTALPHA, D3DBLEND_ONE, D3DBLENDOP_ADD, D3DCMP_ALWAYS, D3DFOG_LINEAR,
        D3DFVF_DIFFUSE, D3DFVF_NORMAL, D3DFVF_XYZ, D3DFVF_XYZRHW, parse_fvf,
    };
    use crate::gdi32::IRect;

    fn layout(fvf: u32, stride: u32) -> VertexLayout {
        match parse_fvf(fvf) {
            Some(parsed) => VertexLayout::from_fvf(&parsed, stride),
            None => VertexLayout {
                stride,
                pre_transformed: false,
                color_offset: None,
                uv_offset: None,
            },
        }
    }

    /// The attribute offsets follow `parse_vertex`'s read order: position,
    /// normal, diffuse, specular, then the texture coordinates.
    #[test]
    fn attribute_offsets_follow_the_fvf_decode_order() {
        // XYZ | DIFFUSE | TEX1: position 12, no normal, color at 12, uv at 16.
        let with_color = layout(D3DFVF_XYZ | D3DFVF_DIFFUSE | 0x0100, 24);
        assert_eq!(with_color.color_offset, Some(12));
        assert_eq!(with_color.uv_offset, Some(16));
        assert!(!with_color.pre_transformed);

        // XYZ | NORMAL | DIFFUSE | TEX1: the normal shifts everything by 12.
        let with_normal = layout(D3DFVF_XYZ | D3DFVF_NORMAL | D3DFVF_DIFFUSE | 0x0100, 36);
        assert_eq!(with_normal.color_offset, Some(24));
        assert_eq!(with_normal.uv_offset, Some(28));

        // XYZRHW: a 16-byte position.
        let pre = layout(D3DFVF_XYZRHW | D3DFVF_DIFFUSE | 0x0100, 28);
        assert!(pre.pre_transformed);
        assert_eq!(pre.color_offset, Some(16));
        assert_eq!(pre.uv_offset, Some(20));

        // XYZ only: no attributes beyond the position.
        let bare = layout(D3DFVF_XYZ, 12);
        assert_eq!(bare.color_offset, None);
        assert_eq!(bare.uv_offset, None);
    }

    /// The D3D9 factor/op/compare mapping, including the 0RGB alpha folding that
    /// keeps `DESTALPHA`/`INVDESTALPHA` identical to the CPU renderer.
    #[test]
    fn state_values_map_onto_their_wgpu_equivalents() {
        assert_eq!(blend_factor(D3DBLEND_ZERO), wgpu::BlendFactor::Zero);
        assert_eq!(blend_factor(D3DBLEND_ONE), wgpu::BlendFactor::One);
        assert_eq!(blend_factor(D3DBLEND_SRCALPHA), wgpu::BlendFactor::SrcAlpha);
        assert_eq!(
            blend_factor(D3DBLEND_INVSRCALPHA),
            wgpu::BlendFactor::OneMinusSrcAlpha
        );
        assert_eq!(blend_factor(D3DBLEND_SRCCOLOR), wgpu::BlendFactor::Src);
        assert_eq!(
            blend_factor(D3DBLEND_INVSRCCOLOR),
            wgpu::BlendFactor::OneMinusSrc
        );
        assert_eq!(blend_factor(D3DBLEND_DESTCOLOR), wgpu::BlendFactor::Dst);
        assert_eq!(
            blend_factor(D3DBLEND_INVDESTCOLOR),
            wgpu::BlendFactor::OneMinusDst
        );
        // The CPU blend stage resolves DESTALPHA to 0 and INVDESTALPHA to 255.
        assert_eq!(blend_factor(D3DBLEND_DESTALPHA), wgpu::BlendFactor::Zero);
        assert_eq!(blend_factor(D3DBLEND_INVDESTALPHA), wgpu::BlendFactor::One);

        assert_eq!(blend_operation(D3DBLENDOP_ADD), wgpu::BlendOperation::Add);
        assert_eq!(
            blend_operation(D3DBLENDOP_SUBTRACT),
            wgpu::BlendOperation::Subtract
        );
        assert_eq!(
            blend_operation(D3DBLENDOP_REVSUBTRACT),
            wgpu::BlendOperation::ReverseSubtract
        );

        assert_eq!(compare_function(D3DCMP_LESS), wgpu::CompareFunction::Less);
        assert_eq!(
            compare_function(D3DCMP_LESSEQUAL),
            wgpu::CompareFunction::LessEqual
        );
        assert_eq!(
            compare_function(D3DCMP_GREATEREQUAL),
            wgpu::CompareFunction::GreaterEqual
        );
        assert_eq!(
            compare_function(D3DCMP_NOTEQUAL),
            wgpu::CompareFunction::NotEqual
        );
        assert_eq!(compare_function(D3DCMP_EQUAL), wgpu::CompareFunction::Equal);
        assert_eq!(compare_function(D3DCMP_NEVER), wgpu::CompareFunction::Never);
        assert_eq!(
            compare_function(D3DCMP_ALWAYS),
            wgpu::CompareFunction::Always
        );
    }

    /// The uniform block puts every value at the offset `wgsl::UNIFORMS`
    /// declares, and the pre-transformed path zeroes the matrix instead of
    /// leaving it uninitialised.
    #[test]
    fn the_uniform_block_matches_the_declared_layout() {
        let state = DrawState {
            vertex_shader: 0,
            pixel_shader: 0,
            transform: Transform::WorldViewProjection([1.0; 16]),
            target: (320, 240),
            viewport: super::super::state::ViewportState {
                x: 0,
                y: 0,
                width: 320,
                height: 240,
                min_z: 0.25,
                max_z: 0.75,
            },
            scissor: None,
            has_diffuse: false,
            has_uv: false,
            stage: None,
            blend: None,
            depth: super::super::state::DepthState::disabled(),
            alpha_test: Some(super::super::state::AlphaTest {
                func: D3DCMP_LESSEQUAL,
                reference: 128,
            }),
            fog: super::super::state::Fog::Pixel(D3DFOG_LINEAR),
            fog_params: super::super::state::FogParams {
                color: 0x00FF_8040,
                start: 1.0,
                end: 9.0,
                density: 0.5,
            },
        };
        let bytes = uniform_bytes(&state, None);
        let read = |offset: usize| {
            let raw: [u8; 4] = bytes
                .get(offset..offset + 4)
                .and_then(|slice| slice.try_into().ok())
                .unwrap_or([0; 4]);
            f32::from_ne_bytes(raw)
        };
        assert_eq!(read(0), 1.0, "wvp starts the block");
        assert_eq!(read(60), 1.0, "wvp is 16 floats");
        assert_eq!(read(64), 320.0, "target width");
        assert_eq!(read(68), 240.0, "target height");
        assert_eq!(read(72), 0.25, "MinZ");
        assert_eq!(read(76), 0.75, "MaxZ");
        assert_eq!(read(80), 1.0, "fog red");
        assert!((read(84) - 128.0 / 255.0).abs() < 1.0e-6, "fog green");
        assert_eq!(read(96), 1.0, "fog start");
        assert_eq!(read(100), 9.0, "fog end");
        assert_eq!(read(104), 0.5, "fog density");
        assert_eq!(read(112), 128.0, "alpha reference");

        let pre = DrawState {
            vertex_shader: 0,
            pixel_shader: 0,
            transform: Transform::PreTransformed,
            ..state
        };
        let bytes = uniform_bytes(&pre, None);
        assert_eq!(&bytes[0..64], &[0_u8; 64], "the matrix is zeroed");
    }

    /// The viewport is the whole target for `XYZRHW` (its shader emits NDC) and
    /// D3D9's own viewport, clamped, otherwise.
    #[test]
    fn the_viewport_depends_on_the_transform_path() {
        use super::super::state::{DepthState, Fog, ViewportState};
        let base = DrawState {
            vertex_shader: 0,
            pixel_shader: 0,
            transform: Transform::PreTransformed,
            target: (64, 32),
            viewport: ViewportState {
                x: 8,
                y: 4,
                width: 100,
                height: 100,
                min_z: 0.0,
                max_z: 1.0,
            },
            scissor: None,
            has_diffuse: true,
            has_uv: false,
            stage: None,
            blend: None,
            depth: DepthState::disabled(),
            alpha_test: None,
            fog: Fog::Off,
            fog_params: super::super::state::FogParams {
                color: 0,
                start: 0.0,
                end: 1.0,
                density: 1.0,
            },
        };
        assert_eq!(
            viewport_for(&base, 64, 32),
            ((0.0, 0.0, 64.0, 32.0), (0.0, 1.0))
        );
        let transformed = DrawState {
            vertex_shader: 0,
            pixel_shader: 0,
            transform: Transform::WorldViewProjection([0.0; 16]),
            ..base
        };
        // Clamped to the target: x 8, width 100 → 56.
        assert_eq!(
            viewport_for(&transformed, 64, 32),
            ((8.0, 4.0, 56.0, 28.0), (0.0, 1.0))
        );
    }

    /// The scissor is the clipped rect, the whole target when the test is off,
    /// and an empty rect for a rect that clips to nothing (wgpu rejects an empty
    /// scissor, so a degenerate one must not reach `set_scissor_rect`).
    #[test]
    fn the_scissor_clips_to_the_target() {
        use super::super::state::{DepthState, Fog, ViewportState};
        let mut state = DrawState {
            vertex_shader: 0,
            pixel_shader: 0,
            transform: Transform::PreTransformed,
            target: (64, 32),
            viewport: ViewportState {
                x: 0,
                y: 0,
                width: 64,
                height: 32,
                min_z: 0.0,
                max_z: 1.0,
            },
            scissor: None,
            has_diffuse: true,
            has_uv: false,
            stage: None,
            blend: None,
            depth: DepthState::disabled(),
            alpha_test: None,
            fog: Fog::Off,
            fog_params: super::super::state::FogParams {
                color: 0,
                start: 0.0,
                end: 1.0,
                density: 1.0,
            },
        };
        assert_eq!(scissor_for(&state, 64, 32), Some((0, 0, 64, 32)));
        state.scissor = Some(IRect {
            left: -4,
            top: 8,
            right: 20,
            bottom: 100,
        });
        assert_eq!(scissor_for(&state, 64, 32), Some((0, 8, 20, 24)));
        state.scissor = Some(IRect {
            left: 70,
            top: 2,
            right: 80,
            bottom: 9,
        });
        assert_eq!(scissor_for(&state, 64, 32), None, "clips to nothing");
    }
}
