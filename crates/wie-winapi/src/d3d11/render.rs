//! The GPU replay behind `d3d11.dll`: pipelines compiled from translated shader
//! source, one command buffer per submission, and the resource caches the
//! commands are bound from.
//!
//! # Two phases, because a pass borrows its attachments
//!
//! A submission runs as [`Renderer::warm`] then [`Renderer::encode`]:
//!
//! * **warm** creates everything that needs `&mut` — the Metal pipeline for each
//!   distinct draw signature, the buffers and textures the commands bind. It
//!   resolves a [`PipelineKey`] for every draw and caches the result;
//! * **encode** replays the commands with `&self` only, opening one render pass
//!   per attachment set and one compute encoder per dispatch.
//!
//! The split exists because a render pass borrows the textures it draws into:
//! creating a pipeline *inside* the pass would need `&mut self` while that
//! borrow is live. Warming first costs one extra walk over the command list and
//! leaves the encoder phase borrowing only immutable state.
//!
//! # What reaches Metal
//!
//! | D3D11 call | Metal object |
//! |---|---|
//! | `CreateVertexShader` + `CreatePixelShader` | one `RenderPipelineState` per (shader pair, attachment formats, blend/depth/raster state, topology, vertex strides) |
//! | `CreateComputeShader` | one `ComputePipeline` |
//! | `ClearRenderTargetView` / `ClearDepthStencilView` | a pass load action |
//! | `Draw*` | `drawPrimitives` / `drawIndexedPrimitives` |
//! | `CreateGeometryShader` + a `Draw` | two compute kernels and a pass-through render pipeline ([`super::geometry`]) |
//! | `Dispatch` | `dispatchThreadgroups` |
//! | `CopyResource` / `CopySubresourceRegion` / `ResolveSubresource` | a `BlitEncoder` copy |
//! | `UpdateSubresource` / `Unmap` | `replaceRegion` / `Buffer::with_data` |
//!
//! # No `unsafe`, no `unwrap`
//!
//! Every Metal call goes through `safe-metal`, which owns its `unsafe` blocks
//! and validates its arguments; a refusal is a `String` this module logs or
//! returns, never a panic in the middle of a guest's frame.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use safe_metal::buffer::{Buffer, StorageMode as BufferStorage};
use safe_metal::compute::ComputePipeline;
use safe_metal::depth_stencil::{DepthStencilDescriptor, DepthStencilState};
use safe_metal::library::{CompileOptions, Function, FunctionKind, Library};
use safe_metal::pipeline::{
    MAX_VERTEX_BUFFERS, RenderPipelineState, VertexAttribute, VertexBufferLayout, VertexDescriptor,
};
use safe_metal::sampler::{SamplerDescriptor, SamplerState};
use safe_metal::texture::{
    PixelFormat, StorageMode as TextureStorage, Texture, TextureDescriptor, TextureType,
    TextureUsage,
};

use super::encode::PipelineKey;
use super::formats::{
    blend_attachment, pixel_format, render_pipeline_descriptor, sampler_descriptor, texture_usage,
    topology_class, vertex_format,
};
use super::geometry::{GeometryDraw, GeometryKernels, GeometryKey};
use super::state::{Bindings, Command, D3d11State, ResourceKind, SamplerDesc, StateDesc};
use super::tessellation::{HullKernels, TessellationDraw, TessellationKey};
use crate::gpu::{GpuDevice, stats};

/// Vertex attribute indices Metal addresses: `0..=30`.
///
/// The same bound `safe-metal` enforces on a `VertexDescriptor`, named here
/// because a shader's highest input register decides how many entries the
/// positional list needs.
const ATTRIBUTE_SLOTS: usize = MAX_VERTEX_BUFFERS as usize;

/// The entry point of `library` that runs at `kind`.
///
/// Resolved by function type rather than by name: the Metal writer renames an
/// entry point called `main` to `main_`, so the name the translation reports is
/// not the name `MTLLibrary::newFunctionWithName` answers to.
pub(super) fn stage_function(library: &Library, kind: FunctionKind) -> Result<Function, String> {
    for name in library.function_names() {
        let Ok(function) = library.function(&name) else {
            continue;
        };
        if function.kind() == kind {
            return Ok(function);
        }
    }
    Err(format!("the translated shader has no {kind:?} entry point"))
}

/// A cached GPU buffer: the object plus the CPU-write version it holds.
pub(crate) struct CachedBuffer {
    pub(crate) buffer: Arc<Buffer>,
    pub(crate) version: u64,
}

/// A cached GPU texture, with the shape it was created at.
pub(crate) struct CachedTexture {
    pub(crate) texture: Arc<Texture>,
    pub(crate) version: u64,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) format: u32,
    pub(crate) mip_levels: u32,
    pub(crate) sample_count: u32,
}

impl std::fmt::Debug for Renderer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Renderer")
            .field("pipelines", &self.pipelines.len())
            .field("compute", &self.compute.len())
            .field("buffers", &self.buffers.len())
            .field("textures", &self.textures.len())
            .field("geometry", &self.geometry_plans.len())
            .field("tessellation", &self.tessellation_plans.len())
            .finish_non_exhaustive()
    }
}

/// The GPU replay for one process device.
pub(crate) struct Renderer {
    pub(crate) device: Arc<GpuDevice>,
    pub(crate) pipelines: HashMap<PipelineKey, RenderPipelineState>,
    pub(crate) compute: HashMap<u64, ComputePipeline>,
    pub(crate) buffers: HashMap<u64, CachedBuffer>,
    pub(crate) textures: HashMap<u64, CachedTexture>,
    pub(crate) depth_states: HashMap<super::state::DepthStencilDesc, DepthStencilState>,
    pub(crate) samplers: HashMap<SamplerDesc, SamplerState>,
    /// The lowered geometry pre-passes, one per (shader pair, row-buffer size).
    pub(crate) geometry_plans: HashMap<GeometryKey, crate::gpu::shader::geometry::GeometryPlan>,
    /// The compute kernels of each pre-pass.
    pub(crate) geometry_kernels: HashMap<GeometryKey, GeometryKernels>,
    /// The pipeline each geometry draw's pass-through stage draws with.
    pub(crate) geometry_render: HashMap<PipelineKey, RenderPipelineState>,
    /// Which geometry refusals have already been logged, so a draw that repeats
    /// does not repeat its reason every frame.
    pub(crate) geometry_refusals: HashSet<&'static str>,
    /// The pre-pass of each command in the current submission, indexed by its
    /// position in the list.
    pub(crate) prepasses: Vec<Option<GeometryDraw>>,
    /// The lowered halves of each tessellation pre-pass: the control-point half,
    /// keyed by the bucket its control points need, and the domain half, keyed by
    /// the bucket its tessellated vertices need.
    pub(crate) tessellation_plans: HashMap<TessellationKey, crate::gpu::shader::hull::HullPrefix>,
    pub(crate) tessellation_domain_plans:
        HashMap<TessellationKey, crate::gpu::shader::hull::DomainStage>,
    /// The compute kernels of each half.
    pub(crate) tessellation_kernels: HashMap<TessellationKey, HullKernels>,
    pub(crate) tessellation_compute: HashMap<TessellationKey, ComputePipeline>,
    /// The pipeline each tessellated draw's pass-through stage draws with.
    pub(crate) tessellation_render: HashMap<PipelineKey, RenderPipelineState>,
    /// Which tessellation refusals have already been logged.
    pub(crate) tessellation_refusals: HashSet<&'static str>,
    /// The tessellation pre-pass of each command in the current submission.
    pub(crate) tessellations: Vec<Option<TessellationDraw>>,
    /// A 1×1 opaque white texture and a 16-byte zero buffer, bound where the
    /// guest left a slot empty: Metal requires every argument a shader declares
    /// to be bound, and D3D's answer for an unbound one is a zero read.
    pub(crate) white: Arc<Texture>,
    pub(crate) zero: Arc<Buffer>,
    /// The sampler bound where the guest left a sampler slot empty.
    pub(crate) default_sampler: SamplerState,
}

/// The positional attribute list Metal needs for `inputs`.
///
/// Metal numbers a vertex attribute by its position in the descriptor, and the
/// translated shader addresses its inputs by the D3D register its signature
/// names (`v3` is `[[attribute(3)]]`), so entry `n` has to be the input the
/// shader reads in `v<n>`. A register the shader skips leaves a gap, which is
/// filled by repeating an element the draw already feeds: Metal must see an
/// attribute at every index below the highest the shader reads, and a repeated
/// fetch of a value nothing reads costs one attribute, not a wrong draw.
///
/// `None` when no input is bound at all, or when a register has no slot in a
/// list of `count` entries — which is how an out-of-range `v#` is refused.
fn positional_attributes(
    inputs: impl IntoIterator<Item = (u32, VertexAttribute)>,
    count: usize,
) -> Option<Vec<VertexAttribute>> {
    let mut slots: Vec<Option<VertexAttribute>> = vec![None; count];
    for (register, attribute) in inputs {
        let index = usize::try_from(register).ok()?;
        *slots.get_mut(index)? = Some(attribute);
    }
    let filler = *slots.iter().flatten().next()?;
    Some(
        slots
            .into_iter()
            .map(|slot| slot.unwrap_or(filler))
            .collect(),
    )
}

impl Renderer {
    /// Build a replay on `device`, creating the placeholders every shader may
    /// fall back to.
    pub(crate) fn new(device: Arc<GpuDevice>) -> Result<Self, String> {
        let white = Texture::new(
            device.device(),
            &TextureDescriptor::new(1, 1, PixelFormat::Rgba8Unorm)
                .with_storage_mode(TextureStorage::Shared)
                .with_usage(TextureUsage::SHADER_READ),
        )
        .map_err(|error| format!("placeholder texture: {error}"))?;
        white
            .replace_region(0, 0, 0, 1, 1, &[255, 255, 255, 255], 4)
            .map_err(|error| format!("placeholder texture upload: {error}"))?;
        let zero = Buffer::with_data(device.device(), &[0_u8; 16], BufferStorage::Shared)
            .map_err(|error| format!("placeholder buffer: {error}"))?;
        let default_sampler = SamplerState::new(
            device.device(),
            &SamplerDescriptor::new().with_lod_range(0.0, f32::MAX),
        )
        .map_err(|error| format!("default sampler: {error}"))?;
        Ok(Self {
            device,
            pipelines: HashMap::new(),
            compute: HashMap::new(),
            buffers: HashMap::new(),
            textures: HashMap::new(),
            depth_states: HashMap::new(),
            samplers: HashMap::new(),
            geometry_plans: HashMap::new(),
            geometry_kernels: HashMap::new(),
            geometry_render: HashMap::new(),
            geometry_refusals: HashSet::new(),
            prepasses: Vec::new(),
            tessellation_plans: HashMap::new(),
            tessellation_domain_plans: HashMap::new(),
            tessellation_kernels: HashMap::new(),
            tessellation_compute: HashMap::new(),
            tessellation_render: HashMap::new(),
            tessellation_refusals: HashSet::new(),
            tessellations: Vec::new(),
            white: Arc::new(white),
            zero: Arc::new(zero),
            default_sampler,
        })
    }

    /// Execute one command list: warm the caches, encode, commit, and report the
    /// frame to the swap chain target it drew into.
    ///
    /// A no-op when there is nothing to replay, which is what keeps a guest that
    /// only binds state from paying for a submission.
    pub(crate) fn submit(
        &mut self,
        commands: &[Command],
        state: &D3d11State,
    ) -> Result<(), String> {
        if commands.is_empty() {
            return Ok(());
        }
        self.warm(commands, state)?;
        let command_buffer = self
            .device
            .queue()
            .command_buffer()
            .map_err(|error| format!("command buffer: {error}"))?;
        let presentation = self.encode(commands, state, &command_buffer)?;
        if let Some((target, index)) = presentation.as_ref() {
            // The completion handler is what makes the surface publishable: it
            // records which surface finished, so `presented_surface` can only
            // hand the compositor one the GPU is done with.
            let published = Arc::clone(target);
            let surface = *index;
            command_buffer.add_completed_handler(move |status| {
                published.finish_frame(status.is_terminal().then_some(surface));
            });
            target.frame_started();
        }
        let committed = command_buffer.commit();
        stats::add_command_buffer();
        // A test reads the result of a submission back through the CPU, so it
        // has to be finished before `submit` returns; nothing else waits.
        #[cfg(test)]
        committed.wait_until_completed();
        if let Some(error) = committed.error() {
            if let Some((target, _)) = presentation.as_ref() {
                target.finish_frame(None);
            }
            return Err(format!("submit: {error}"));
        }
        Ok(())
    }

    /// Create everything the replay will need, so [`Self::encode`] can borrow
    /// the caches immutably while its pass is open.
    fn warm(&mut self, commands: &[Command], state: &D3d11State) -> Result<(), String> {
        // The pre-passes are per command: this walk uploads every command before
        // the encoder replays any of them, so a shared buffer set would hold only
        // the last draw's rows.
        self.prepasses.clear();
        self.prepasses.resize_with(commands.len(), || None);
        self.tessellations.clear();
        self.tessellations.resize_with(commands.len(), || None);
        for (index, command) in commands.iter().enumerate() {
            match command {
                Command::Draw { bindings, args } if bindings.hull.shader.is_some() => {
                    self.upload_bindings(bindings, state)?;
                    self.warm_states(bindings, state);
                    let prepass = self.warm_tessellation(bindings, *args, state);
                    if let Some(prepass) = prepass {
                        self.tessellations[index] = Some(prepass);
                    }
                }
                Command::DrawIndirect { bindings, .. } if bindings.hull.shader.is_some() => {
                    // An indirect draw's patch count lives in a buffer the CPU
                    // does not read, so a pre-pass cannot be sized for it.
                    self.refuse_once("tess-indirect", "an indirect draw through a hull shader");
                }
                Command::Draw { bindings, args } if bindings.geometry.shader.is_some() => {
                    self.upload_bindings(bindings, state)?;
                    self.warm_states(bindings, state);
                    let prepass = self.warm_geometry(bindings, *args, state);
                    if let Some(prepass) = prepass {
                        self.prepasses[index] = Some(prepass);
                    }
                }
                Command::DrawIndirect { bindings, .. } if bindings.geometry.shader.is_some() => {
                    // An indirect draw's primitive count lives in a buffer the
                    // CPU does not read, so a pre-pass cannot be sized for it.
                    self.refuse_once(
                        "geometry-indirect",
                        "an indirect draw through a geometry shader",
                    );
                }
                Command::Draw { bindings, .. } | Command::DrawIndirect { bindings, .. } => {
                    self.upload_bindings(bindings, state)?;
                    self.pipeline_for(bindings, state)?;
                    self.warm_states(bindings, state);
                }
                Command::Dispatch { bindings, .. } | Command::DispatchIndirect { bindings, .. } => {
                    self.upload_bindings(bindings, state)?;
                    self.warm_states(bindings, state);
                    if let Some(shader) = bindings.shaders[2] {
                        self.compute_for(shader, state)?;
                    }
                }
                Command::ClearRenderTarget { view, .. }
                | Command::ClearDepthStencil { view, .. } => {
                    if let Some(record) = state.view(*view) {
                        self.upload_attachment(record.resource, state)?;
                    }
                }
                Command::GenerateMips { view } => {
                    if let Some(record) = state.view(*view) {
                        self.upload_texture(record.resource, state)?;
                    }
                }
                Command::ResolveSubresource { dest, source, .. } => {
                    self.upload_texture(*source, state)?;
                    self.upload_texture(*dest, state)?;
                }
            }
        }
        Ok(())
    }

    /// Upload every resource a draw's bindings name, and the attachments it
    /// draws into.
    fn upload_bindings(&mut self, bindings: &Bindings, state: &D3d11State) -> Result<(), String> {
        for (resource, _, _) in &bindings.vertex_buffers {
            self.upload_buffer(*resource, state)?;
        }
        if let Some((resource, _, _)) = bindings.index_buffer {
            self.upload_buffer(resource, state)?;
        }
        for bindings_stage in &bindings.constant_buffers {
            for resource in bindings_stage {
                self.upload_buffer(*resource, state)?;
            }
        }
        for bindings_stage in &bindings.shader_resources {
            for resource in bindings_stage {
                self.upload_texture(*resource, state)?;
            }
        }
        for resource in &bindings.geometry.constant_buffers {
            self.upload_buffer(*resource, state)?;
        }
        for resource in &bindings.geometry.shader_resources {
            self.upload_texture(*resource, state)?;
        }
        for view in &bindings.unordered_access {
            if let Some(record) = state.view(*view) {
                self.upload_texture(record.resource, state)?;
            }
        }
        for view in &bindings.render_targets {
            if let Some(record) = state.view(*view) {
                self.upload_attachment(record.resource, state)?;
            }
        }
        if let Some(view) = bindings.depth_stencil
            && let Some(record) = state.view(view)
        {
            self.upload_attachment(record.resource, state)?;
        }
        Ok(())
    }

    /// Upload an attachment resource — skipped when it is a swap chain
    /// backbuffer, whose texels live in the target's own textures.
    fn upload_attachment(&mut self, resource: u64, state: &D3d11State) -> Result<(), String> {
        if state
            .resource(resource)
            .is_some_and(|record| record.swap_chain.is_some())
        {
            return Ok(());
        }
        self.upload_texture(resource, state)
    }

    /// The GPU buffer for a guest buffer, re-uploaded when its bytes moved.
    fn upload_buffer(&mut self, object: u64, state: &D3d11State) -> Result<(), String> {
        let Some(record) = state.resource(object) else {
            return Ok(());
        };
        if record.kind != ResourceKind::Buffer {
            return Ok(());
        }
        if let Some(cached) = self.buffers.get(&object)
            && cached.version == record.version
        {
            return Ok(());
        }
        // Metal refuses a zero-length buffer; the placeholder stands in and a
        // fetch from it reports an out-of-bounds draw instead of a crash.
        let bytes: &[u8] = if record.bytes.is_empty() {
            &[0_u8; 16]
        } else {
            &record.bytes
        };
        let buffer = Buffer::with_data(self.device.device(), bytes, BufferStorage::Shared)
            .map_err(|error| format!("buffer {object:#x} upload: {error}"))?;
        self.buffers.insert(
            object,
            CachedBuffer {
                buffer: Arc::new(buffer),
                version: record.version,
            },
        );
        Ok(())
    }

    /// The GPU texture for a guest texture, created or re-uploaded as needed.
    fn upload_texture(&mut self, object: u64, state: &D3d11State) -> Result<(), String> {
        let Some(record) = state.resource(object) else {
            return Ok(());
        };
        if record.kind == ResourceKind::Buffer || record.swap_chain.is_some() {
            // A backbuffer's texels are the target's; nothing to upload.
            return Ok(());
        }
        let samples = record.samples();
        let reusable = self.textures.get(&object).is_some_and(|cached| {
            cached.width == record.width
                && cached.height == record.height
                && cached.format == record.format
                && cached.mip_levels == record.mip_levels.max(1)
                && cached.sample_count == samples
        });
        if !reusable {
            let Some(format) = pixel_format(record.format) else {
                return Ok(());
            };
            let descriptor =
                TextureDescriptor::new(record.width.max(1), record.height.max(1), format)
                    .with_mip_levels(record.mip_levels.max(1))
                    .with_sample_count(samples);
            // A multisampled texture is an attachment and nothing else: Metal
            // refuses shared storage and shader reads on it, and its samples are
            // written by the GPU, so there is no mirror to upload.
            let descriptor = if samples > 1 {
                descriptor
                    .with_texture_type(TextureType::D2Multisample)
                    .with_storage_mode(TextureStorage::Private)
                    .with_usage(TextureUsage::RENDER_TARGET)
            } else {
                descriptor
                    // Shared so `replace_region` can upload the CPU mirror; every
                    // format WIE models here is uncompressed, which Shared accepts.
                    .with_storage_mode(TextureStorage::Shared)
                    .with_usage(texture_usage(record.bind))
            };
            let texture = Texture::new(self.device.device(), &descriptor)
                .map_err(|error| format!("texture {object:#x} creation: {error}"))?;
            self.textures.insert(
                object,
                CachedTexture {
                    texture: Arc::new(texture),
                    // A fresh texture holds nothing: force the upload below.
                    version: u64::MAX,
                    width: record.width,
                    height: record.height,
                    format: record.format,
                    mip_levels: record.mip_levels.max(1),
                    sample_count: samples,
                },
            );
        }
        let Some(cached) = self.textures.get_mut(&object) else {
            return Ok(());
        };
        if cached.version == record.version {
            return Ok(());
        }
        if samples > 1 {
            // A private multisampled texture cannot be written from the CPU at
            // all: its texels are the GPU's, and `replace_region` would be
            // refused. The mirror stays the CPU's record of nothing.
            cached.version = record.version;
            return Ok(());
        }
        for mip in 0..record.mip_levels.max(1) {
            let Some(bytes) = record.mip_bytes(mip) else {
                continue;
            };
            let width = (record.width >> mip).max(1);
            let height = (record.height >> mip).max(1);
            if bytes.is_empty() {
                continue;
            }
            // A refusal is a region/format mismatch the pipeline would reject
            // anyway; report it and keep the previous texels.
            if let Err(error) = cached.texture.replace_region(
                mip,
                0,
                0,
                width,
                height,
                bytes,
                record.row_pitch(mip),
            ) {
                tracing::debug!(
                    target: "wiegui",
                    %error,
                    object,
                    mip,
                    "D3D11 texture upload skipped"
                );
            }
        }
        cached.version = record.version;
        Ok(())
    }

    /// The `DXGI_FORMAT` a view's attachment is created with.
    pub(crate) fn attachment_format(&self, view: u64, state: &D3d11State) -> Option<u32> {
        let record = state.view(view)?;
        if record.format != 0 {
            return Some(record.format);
        }
        let resource = state.resource(record.resource)?;
        // A backbuffer is always the target's `Bgra8Unorm`, whatever the guest
        // asked the view for: the texels are the presenter's.
        if resource.swap_chain.is_some() {
            return Some(super::encode::DXGI_B8G8R8A8_UNORM);
        }
        Some(resource.format)
    }

    /// How many samples the colour attachment a draw renders into carries.
    ///
    /// Metal bakes the sample count into the pipeline, so a draw into a
    /// multisampled target needs a pipeline built for it — one sample otherwise.
    pub(crate) fn attachment_samples(&self, view: u64, state: &D3d11State) -> u32 {
        let Some(record) = state.view(view) else {
            return 1;
        };
        state
            .resource(record.resource)
            .map_or(1, super::state::ResourceRecord::samples)
    }

    /// The `PipelineKey` a draw resolves to, or `None` when the draw cannot
    /// reach Metal (no shader pair, or no colour attachment).
    pub(crate) fn pipeline_key(
        &self,
        bindings: &Bindings,
        state: &D3d11State,
    ) -> Option<PipelineKey> {
        let vertex_shader = bindings.shaders[0]?;
        let pixel_shader = bindings.shaders[1]?;
        let color_view = *bindings.render_targets.first()?;
        let color_format = self.attachment_format(color_view, state)?;
        let depth_format = bindings
            .depth_stencil
            .and_then(|view| state.view(view))
            .map(|view| view.format)
            .unwrap_or(0);
        let blend = bindings
            .blend_state
            .and_then(|object| state.state(object))
            .and_then(|desc| match desc {
                StateDesc::Blend(desc) => Some(*desc),
                _ => None,
            })
            .unwrap_or_default();
        let depth_stencil = bindings
            .depth_stencil_state
            .and_then(|object| state.state(object))
            .and_then(|desc| match desc {
                StateDesc::DepthStencil(desc) => Some(*desc),
                _ => None,
            })
            .unwrap_or_default();
        let rasterizer = bindings
            .rasterizer_state
            .and_then(|object| state.state(object))
            .and_then(|desc| match desc {
                StateDesc::Rasterizer(desc) => Some(*desc),
                _ => None,
            })
            .unwrap_or_default();
        Some(PipelineKey {
            vertex_shader,
            pixel_shader,
            input_layout: bindings.input_layout.unwrap_or(0),
            color_format,
            depth_format,
            blend,
            depth_stencil,
            rasterizer,
            topology: topology_class(bindings.topology),
            sample_count: self.attachment_samples(color_view, state),
            strides: bindings
                .vertex_buffers
                .iter()
                .enumerate()
                .map(|(slot, (_, stride, _))| (u32::try_from(slot).unwrap_or(0), *stride))
                .collect(),
        })
    }

    /// The compiled pipeline for a draw, creating it on first use.
    fn pipeline_for(&mut self, bindings: &Bindings, state: &D3d11State) -> Result<(), String> {
        let Some(key) = self.pipeline_key(bindings, state) else {
            return Ok(());
        };
        if self.pipelines.contains_key(&key) {
            return Ok(());
        }
        let Some(vertex) = state.shader(key.vertex_shader) else {
            return Ok(());
        };
        let Some(pixel) = state.shader(key.pixel_shader) else {
            return Ok(());
        };
        let (Some(vertex_program), Some(pixel_program)) = (&vertex.program, &pixel.program) else {
            // A shader the front end refused: the draw is a no-op rather than a
            // wrong picture. The refusal was logged where it happened.
            return Ok(());
        };
        let Some(color_format) = pixel_format(key.color_format) else {
            return Ok(());
        };
        // One library per stage: each translated program carries its own copy of
        // the prelude, so handing both to one `MTLLibrary` would redefine its
        // helper types. A descriptor's functions may come from different
        // libraries, and each `MTLFunction` keeps its library alive.
        let vertex_library = Library::from_source(
            self.device.device(),
            &vertex_program.msl_source,
            &CompileOptions::default(),
        )
        .map_err(|error| format!("vertex shader compile: {error}"))?;
        let pixel_library = Library::from_source(
            self.device.device(),
            &pixel_program.msl_source,
            &CompileOptions::default(),
        )
        .map_err(|error| format!("pixel shader compile: {error}"))?;
        let vertex_function = stage_function(&vertex_library, FunctionKind::Vertex)?;
        let pixel_function = stage_function(&pixel_library, FunctionKind::Fragment)?;
        let mut descriptor = render_pipeline_descriptor(vertex_function, pixel_function, &key);
        if let Some(input) = self.vertex_descriptor(&key, state) {
            descriptor = descriptor.with_vertex_descriptor(input);
        }
        descriptor = descriptor.with_color_attachment(0, blend_attachment(key.blend, color_format));
        let pipeline = RenderPipelineState::new(self.device.device(), &descriptor)
            .map_err(|error| format!("render pipeline: {error}"))?;
        stats::add_pipeline();
        self.pipelines.insert(key, pipeline);
        Ok(())
    }

    /// The vertex layout a draw's input layout and shader agree on.
    ///
    /// Metal numbers an attribute by its position in the descriptor, and the
    /// translated shader addresses its inputs by the D3D register its signature
    /// names (`v3` is `[[attribute(3)]]`), so the list is *positional*: entry
    /// `n` is the input the shader reads in `v<n>`. A shader that skips a
    /// register (`v0`, `v2`) leaves a gap at `n = 1`, which is filled by
    /// repeating an element the draw already feeds — Metal must see an
    /// attribute at every index below the shader's highest, and a repeated
    /// fetch of a value nothing reads costs one attribute, not a wrong draw.
    fn vertex_descriptor(&self, key: &PipelineKey, state: &D3d11State) -> Option<VertexDescriptor> {
        let elements = state.input_layout(key.input_layout)?;
        if elements.is_empty() || key.strides.is_empty() {
            return None;
        }
        let vertex = state.shader(key.vertex_shader)?;
        let program = vertex.program.as_ref()?;
        let mut inputs: Vec<&crate::gpu::shader::SignatureParam> = program
            .inputs
            .iter()
            .filter(|input| matches!(input.slot, crate::gpu::shader::SignatureSlot::Location(_)))
            .collect();
        inputs.sort_by_key(|input| input.register);
        let highest = inputs.last().map(|input| input.register)?;
        // Metal addresses vertex attributes 0..30, so an input past that has no
        // slot to live in. The draw then binds no vertex stream rather than the
        // wrong one.
        let Some(count) = usize::try_from(highest)
            .ok()
            .and_then(|highest| highest.checked_add(1))
            .filter(|count| *count <= ATTRIBUTE_SLOTS)
        else {
            tracing::debug!(
                target: "wiegui",
                shader = key.vertex_shader,
                "D3D11: a vertex shader reading v{highest} has no Metal attribute slot"
            );
            return None;
        };
        let mut descriptor = VertexDescriptor::new();
        for (slot, stride) in &key.strides {
            let element = elements.iter().find(|element| element.slot == *slot);
            let per_instance = element.is_some_and(|element| element.per_instance);
            let rate = element.map_or(1, |element| element.step_rate.max(1));
            descriptor = descriptor.with_layout(if per_instance {
                VertexBufferLayout::per_instance(
                    u64::from(*slot),
                    u64::from(*stride),
                    u64::from(rate),
                )
            } else {
                VertexBufferLayout::new(u64::from(*slot), u64::from(*stride))
            });
        }
        let mut bound = Vec::with_capacity(inputs.len());
        for input in inputs {
            let element = elements.iter().find(|element| {
                element.index == input.semantic_index
                    && element.semantic.eq_ignore_ascii_case(&input.semantic)
            })?;
            let format = vertex_format(element.format)?;
            bound.push((
                input.register,
                VertexAttribute::new(format, u64::from(element.offset), u64::from(element.slot)),
            ));
        }
        for attribute in positional_attributes(bound, count)? {
            descriptor = descriptor.with_attribute(attribute);
        }
        Some(descriptor)
    }

    /// The compute pipeline for a shader object, creating it on first use.
    fn compute_for(&mut self, shader: u64, state: &D3d11State) -> Result<(), String> {
        if self.compute.contains_key(&shader) {
            return Ok(());
        }
        let Some(record) = state.shader(shader) else {
            return Ok(());
        };
        let Some(program) = &record.program else {
            return Ok(());
        };
        let library = Library::from_source(
            self.device.device(),
            &program.msl_source,
            &CompileOptions::default(),
        )
        .map_err(|error| format!("compute shader compile: {error}"))?;
        let function = stage_function(&library, FunctionKind::Kernel)?;
        let pipeline = ComputePipeline::new(self.device.device(), &function)
            .map_err(|error| format!("compute pipeline: {error}"))?;
        stats::add_pipeline();
        self.compute.insert(shader, pipeline);
        Ok(())
    }

    /// The GPU buffer a bind site uses, or the zero placeholder.
    pub(crate) fn bound_buffer(&self, object: u64) -> Arc<Buffer> {
        self.buffers.get(&object).map_or_else(
            || Arc::clone(&self.zero),
            |cached| Arc::clone(&cached.buffer),
        )
    }

    /// The GPU texture a bind site uses, or the white placeholder.
    pub(crate) fn bound_texture(&self, object: u64) -> Arc<Texture> {
        self.textures.get(&object).map_or_else(
            || Arc::clone(&self.white),
            |cached| Arc::clone(&cached.texture),
        )
    }

    /// Create and cache the sampler a bind site names.
    pub(crate) fn bound_sampler(&mut self, desc: SamplerDesc) {
        if self.samplers.contains_key(&desc) {
            return;
        }
        match SamplerState::new(self.device.device(), &sampler_descriptor(desc)) {
            Ok(sampler) => {
                self.samplers.insert(desc, sampler);
            }
            Err(error) => {
                tracing::warn!(target: "wiegui", %error, "D3D11: sampler creation failed");
            }
        }
    }

    /// The cached sampler for a description, or the default one.
    pub(crate) fn sampler_for(&self, desc: SamplerDesc) -> &SamplerState {
        self.samplers.get(&desc).unwrap_or(&self.default_sampler)
    }

    /// The depth-stencil state for a description, creating it on first use.
    pub(crate) fn bound_depth_state(
        &mut self,
        desc: super::state::DepthStencilDesc,
    ) -> Option<&DepthStencilState> {
        if !self.depth_states.contains_key(&desc) {
            let descriptor = DepthStencilDescriptor::new()
                .with_depth_compare(super::formats::compare_function(desc.depth_func))
                .with_depth_write(desc.depth_enable && desc.depth_write);
            match DepthStencilState::new(self.device.device(), &descriptor) {
                Ok(state) => {
                    self.depth_states.insert(desc, state);
                }
                Err(error) => {
                    tracing::warn!(target: "wiegui", %error, "D3D11: depth state creation failed");
                    return None;
                }
            }
        }
        self.depth_states.get(&desc)
    }
}

impl Renderer {
    /// Test hook: the number of render pipelines the cache holds.
    #[cfg(test)]
    pub(crate) fn pipeline_count(&self) -> usize {
        self.pipelines.len()
    }
}

#[cfg(test)]
mod tests {
    use safe_metal::pipeline::VertexFormat;

    use super::*;

    /// One four-byte attribute at `offset` in vertex buffer `buffer`.
    fn attribute(offset: u64, buffer: u64) -> VertexAttribute {
        VertexAttribute::new(VertexFormat::Float1, offset, buffer)
    }

    /// A shader reading `v0` and `v2` leaves `attribute(1)` for nothing the
    /// shader reads, and Metal still needs an entry there.
    #[test]
    fn a_skipped_vertex_register_is_filled_by_a_repeated_attribute() {
        let list = positional_attributes([(0, attribute(0, 0)), (2, attribute(16, 0))], 3)
            .expect("a positional list");
        assert_eq!(list.len(), 3);
        assert_eq!(list.first().map(|a| a.offset), Some(0));
        assert_eq!(
            list.get(1),
            list.first(),
            "the gap must repeat an attribute the draw already feeds"
        );
        assert_eq!(list.get(2).map(|a| a.offset), Some(16));
    }

    /// A shader whose registers are already `v0..vN` keeps one attribute each,
    /// in register order.
    #[test]
    fn a_contiguous_vertex_shader_keeps_one_attribute_per_register() {
        let list = positional_attributes([(0, attribute(0, 0)), (1, attribute(12, 3))], 2)
            .expect("a positional list");
        assert_eq!(list, [attribute(0, 0), attribute(12, 3)]);
    }

    /// A register past the list's length has no Metal slot, which the caller
    /// turns into "no vertex stream" rather than a mis-numbered one.
    #[test]
    fn a_register_past_the_attribute_slots_has_no_layout() {
        assert!(positional_attributes([(3, attribute(0, 0))], 3).is_none());
    }
}
