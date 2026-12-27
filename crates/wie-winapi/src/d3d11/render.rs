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
//! | `UpdateSubresource` / `Unmap` | a `BlitEncoder` upload / `Buffer::with_data` |
//!
//! # No `unsafe`, no `unwrap`
//!
//! Every Metal call goes through `safe-metal`, which owns its `unsafe` blocks
//! and validates its arguments; a refusal is a `String` this module logs or
//! returns, never a panic in the middle of a guest's frame.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use safe_metal::blit::{self, TextureRegion};
use safe_metal::buffer::{Buffer, StorageMode as BufferStorage};
use safe_metal::compute::ComputePipeline;
use safe_metal::depth_stencil::{CompareFunction, DepthStencilDescriptor, DepthStencilState};
use safe_metal::library::{Function, FunctionKind, Library};
use safe_metal::pipeline::{
    MAX_VERTEX_BUFFERS, RenderPipelineState, VertexAttribute, VertexBufferLayout, VertexDescriptor,
    VertexFormat,
};
use safe_metal::sampler::{SamplerDescriptor, SamplerState};
use safe_metal::texture::{
    PixelFormat, StorageMode as TextureStorage, Texture, TextureDescriptor, TextureType,
    TextureUsage,
};

use super::dynamic::{covering, missing};
use super::encode::{Attachments, PipelineKey};
use super::formats::{
    pixel_format, render_pipeline_descriptor, resource_format, sampler_descriptor,
    stencil_descriptor, texture_usage, topology_class, vertex_component, vertex_format,
};
use super::geometry::{GeometryDraw, GeometryKernels, GeometryKey, ReorderedDraw};
use super::state::{
    Bindings, BlendDesc, Command, D3d11State, DepthStencilDesc, MAX_RENDER_TARGETS, ResourceKind,
    ResourceRecord, SamplerDesc, StateDesc, SwapChainBacking, ViewShape,
};
use super::tessellation::{HullKernels, TessellationDraw, TessellationKey};
use crate::gpu::shader::{ComponentType, SignatureSlot, TranslateOptions, TranslatedShader};
use crate::gpu::{GpuDevice, libraries, stats};

/// Vertex attribute indices Metal addresses: `0..=30`.
///
/// The same bound `safe-metal` enforces on a `VertexDescriptor`, named here
/// because a shader's highest input register decides how many entries the
/// positional list needs.
const ATTRIBUTE_SLOTS: usize = MAX_VERTEX_BUFFERS as usize;

/// The byte size of the zero pool a draw with incomplete input assembly state
/// fetches from: 64 Ki vertices at the fallback descriptor's 16-byte stride.
const ZERO_VERTEX_BYTES: usize = 1 << 20;

/// The largest buffer kept for reuse once its contents are replaced. A larger
/// one is rare enough to be made anew.
const MAX_SPARE_BYTES: usize = 1 << 20;

/// The smallest GPU copy of a dynamic buffer.
const MIN_DYNAMIC_BYTES: usize = 4096;

/// A host size as Metal counts it.
fn host_len(bytes: usize) -> u64 {
    u64::try_from(bytes).unwrap_or(u64::MAX)
}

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
    /// The generation of the guest's contents `buffer` was made for.
    generation: u64,
    /// The bytes of `buffer` that hold `version`.
    valid: Range<usize>,
}

/// The Metal texture type a view of `shape` is, or `None` for a buffer view.
fn texture_type(shape: ViewShape) -> Option<TextureType> {
    Some(match shape {
        ViewShape::Buffer => return None,
        ViewShape::D1 => TextureType::D1,
        ViewShape::D1Array => TextureType::D1Array,
        ViewShape::D2 => TextureType::D2,
        ViewShape::D2Array => TextureType::D2Array,
        ViewShape::D2Multisample => TextureType::D2Multisample,
        ViewShape::D3 => TextureType::D3,
        ViewShape::Cube => TextureType::Cube,
        ViewShape::CubeArray => TextureType::CubeArray,
    })
}

/// The Metal buffer index vertex stream `slot` is bound at.
///
/// Streams count down from the top of Metal's argument table while a shader's
/// constant buffers count up from
/// [`crate::gpu::shader::CBV_BUFFER_BASE`]: a guest may use all sixteen input
/// slots, and numbering them from zero would run into the constants. The last
/// index is the one the shader translation reserves.
pub(super) const fn stream_index(slot: u32) -> u32 {
    29_u32.saturating_sub(slot)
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

/// What a render pipeline is built from, without the objects of one device.
#[derive(PartialEq, Eq, Hash)]
struct SharedPipelineKey {
    vertex: String,
    pixel: Option<String>,
    input: Option<VertexDescriptor>,
    /// The key with its object ids and strides cleared; `input` has the strides.
    state: PipelineKey,
}

/// The render pipelines of every device so far. Qt opens a device per window,
/// so without this each menu compiles all of its pipelines again.
static SHARED_PIPELINES: std::sync::LazyLock<
    std::sync::Mutex<HashMap<SharedPipelineKey, RenderPipelineState>>,
> = std::sync::LazyLock::new(std::sync::Mutex::default);

/// The GPU replay for one process device.
pub(crate) struct Renderer {
    pub(crate) device: Arc<GpuDevice>,
    pub(crate) pipelines: HashMap<PipelineKey, RenderPipelineState>,
    /// Vertex programs re-lowered for one input layout: keyed by the
    /// `(shader, input layout)` pair, holding a translation whose inputs are
    /// declared in the layout's element types. Only a layout whose element
    /// types disagree with the shader's input signature gets one.
    pub(crate) vertex_variants: HashMap<(u64, u64), TranslatedShader>,
    pub(crate) compute: HashMap<u64, ComputePipeline>,
    pub(crate) buffers: HashMap<u64, CachedBuffer>,
    /// The GPU copy of each guest texture, by resource object.
    pub(crate) textures: HashMap<u64, Arc<Texture>>,
    /// The Metal texture view of each guest view, by view object.
    pub(crate) views: HashMap<u64, Texture>,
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
    /// The draws of the submission whose geometry shader is not needed, by the
    /// command's position like [`Self::prepasses`].
    pub(crate) reordered: Vec<Option<ReorderedDraw>>,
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
    /// A 1×1 opaque white texture and a zero constant buffer of D3D11's largest
    /// size, bound where the
    /// guest left a slot empty: Metal requires every argument a shader declares
    /// to be bound, and D3D's answer for an unbound one is a zero read.
    pub(crate) white: Arc<Texture>,
    pub(crate) zero: Arc<Buffer>,
    /// The zero pool a draw with incomplete input assembly state fetches from.
    pub(crate) zero_vertices: Arc<Buffer>,
    /// The sampler bound where the guest left a sampler slot empty.
    pub(crate) default_sampler: SamplerState,
    /// Every buffer made for reuse, by length. One nothing else holds is free.
    /// shortcut: never shrinks, evict by age if a guest's peak proves large.
    spares: HashMap<usize, Vec<Arc<Buffer>>>,
    /// The reusable buffers the submission being built reads.
    in_use: Vec<Arc<Buffer>>,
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

/// The input registers whose declared signature type differs from the type the
/// input layout's element delivers, paired with the delivered type.
///
/// Only the registers a re-lowering overrides: an element the shader reads
/// through a `float` signature while its `DXGI_FORMAT` fetches `uint` needs
/// the MSL input declared `uint` (Metal pairs the descriptor's format with the
/// declared type) with the numeric conversion done in-shader.
fn input_type_overrides(
    program: &TranslatedShader,
    elements: &[super::state::InputElement],
) -> Vec<(u32, ComponentType)> {
    let mut overrides = Vec::new();
    for input in &program.inputs {
        if !matches!(input.slot, SignatureSlot::Location(_)) {
            continue;
        }
        let Some(element) = elements.iter().find(|element| {
            element.index == input.semantic_index
                && element.semantic.eq_ignore_ascii_case(&input.semantic)
        }) else {
            continue;
        };
        if vertex_format(element.format).is_none() {
            continue;
        }
        let component = vertex_component(element.format);
        if component != input.component {
            overrides.push((input.register, component));
        }
    }
    overrides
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
        let zero = Buffer::with_data(device.device(), &[0_u8; 1 << 16], BufferStorage::Shared)
            .map_err(|error| format!("placeholder buffer: {error}"))?;
        // A draw whose input assembly state is incomplete fetches zeros from
        // here (`vertex_descriptor`), and the fetch scan bounds the read by the
        // buffer's size, so the pool must cover a realistic vertex count: 64 Ki
        // vertices at the fallback's 16-byte stride.
        let zero_vertices = Buffer::with_data(
            device.device(),
            &[0_u8; ZERO_VERTEX_BYTES],
            BufferStorage::Shared,
        )
        .map_err(|error| format!("placeholder vertex pool: {error}"))?;
        let default_sampler = SamplerState::new(
            device.device(),
            &SamplerDescriptor::new().with_lod_range(0.0, f32::MAX),
        )
        .map_err(|error| format!("default sampler: {error}"))?;
        Ok(Self {
            device,
            pipelines: HashMap::new(),
            vertex_variants: HashMap::new(),
            compute: HashMap::new(),
            buffers: HashMap::new(),
            textures: HashMap::new(),
            views: HashMap::new(),
            depth_states: HashMap::new(),
            samplers: HashMap::new(),
            geometry_plans: HashMap::new(),
            geometry_kernels: HashMap::new(),
            geometry_render: HashMap::new(),
            geometry_refusals: HashSet::new(),
            prepasses: Vec::new(),
            reordered: Vec::new(),
            tessellation_plans: HashMap::new(),
            tessellation_domain_plans: HashMap::new(),
            tessellation_kernels: HashMap::new(),
            tessellation_compute: HashMap::new(),
            tessellation_render: HashMap::new(),
            tessellation_refusals: HashSet::new(),
            tessellations: Vec::new(),
            white: Arc::new(white),
            zero: Arc::new(zero),
            zero_vertices: Arc::new(zero_vertices),
            default_sampler,
            spares: HashMap::new(),
            in_use: Vec::new(),
        })
    }

    /// Execute one command list: warm the caches, encode, commit, and note the
    /// swap chain target it drew into.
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
        if let Some((target, index)) = presentation {
            target.note_drawn(index);
        }
        let in_use = std::mem::take(&mut self.in_use);
        if !in_use.is_empty() {
            command_buffer.add_completed_handler(move |_| drop(in_use));
        }
        let committed = command_buffer.commit();
        stats::add_command_buffer();
        // A test reads the result of a submission back through the CPU, so it
        // has to be finished before `submit` returns; nothing else waits.
        #[cfg(test)]
        committed.wait_until_completed();
        if let Some(error) = committed.error() {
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
        self.reordered.clear();
        self.reordered.resize_with(commands.len(), || None);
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
                    if let Some(draw) = self.reordered_draw(bindings, *args, state) {
                        self.pipeline_for(bindings, state)?;
                        self.reordered[index] = Some(draw);
                        continue;
                    }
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
                    if let Command::DrawIndirect { buffer, .. } = command {
                        self.upload_buffer(*buffer, state)?;
                    }
                    self.upload_bindings(bindings, state)?;
                    self.pipeline_for(bindings, state)?;
                    self.warm_states(bindings, state);
                }
                Command::Dispatch { bindings, .. } | Command::DispatchIndirect { bindings, .. } => {
                    if let Command::DispatchIndirect { buffer, .. } = command {
                        self.upload_buffer(*buffer, state)?;
                    }
                    self.upload_bindings(bindings, state)?;
                    self.warm_states(bindings, state);
                    if let Some(shader) = bindings.shaders[2] {
                        self.compute_for(shader, state)?;
                    }
                }
                Command::ClearRenderTarget { view, .. }
                | Command::ClearDepthStencil { view, .. }
                | Command::GenerateMips { view } => self.warm_view(*view, state)?,
                Command::Upload { dest, .. } => self.upload_texture(*dest, state)?,
                Command::CopyTexture { dest, source, .. }
                | Command::ResolveSubresource { dest, source, .. } => {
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
        let prepass = [&bindings.geometry, &bindings.hull, &bindings.domain];
        for resource in bindings
            .constant_buffers
            .iter()
            .chain(prepass.map(|stage| &stage.constant_buffers))
            .flatten()
        {
            self.upload_buffer(*resource, state)?;
        }
        for view in bindings
            .shader_resources
            .iter()
            .chain(prepass.map(|stage| &stage.shader_resources))
            .chain([&bindings.unordered_access, &bindings.render_targets])
            .flatten()
            .chain(&bindings.depth_stencil)
        {
            self.warm_view(*view, state)?;
        }
        Ok(())
    }

    /// Create the GPU copy of the resource `view` names, and the Metal texture
    /// view of the part of it the guest described.
    ///
    /// A swap chain backbuffer needs neither: its texels are the target's own
    /// texture, always read and written whole in the target's format.
    fn warm_view(&mut self, view: u64, state: &D3d11State) -> Result<(), String> {
        let Some(record) = state.view(view) else {
            return Ok(());
        };
        let Some(kind) = texture_type(record.shape) else {
            return self.upload_buffer(record.resource, state);
        };
        self.upload_texture(record.resource, state)?;
        if self.views.contains_key(&view) {
            return Ok(());
        }
        let Some(texture) = self.textures.get(&record.resource) else {
            return Ok(());
        };
        // A depth texture is read through the format it has: Metal cannot
        // reinterpret one, and its depth plane is the channel a shader expects.
        let format = if texture.pixel_format().is_depth() {
            texture.pixel_format()
        } else {
            pixel_format(record.format).unwrap_or(texture.pixel_format())
        };
        let mips = record.mip..record.mip.saturating_add(record.mip_count);
        // The planes of a 3D texture are not slices to Metal.
        let slices = if kind == TextureType::D3 {
            0..1
        } else {
            record.slice..record.slice.saturating_add(record.slice_count)
        };
        let created = texture
            .new_texture_view_range(format, kind, mips, slices)
            .map_err(|error| {
                format!(
                    "view of a {:?} as {:?} {format:?}: {error}",
                    texture.pixel_format(),
                    record.shape
                )
            })?;
        self.views.insert(view, created);
        Ok(())
    }

    /// The Metal texture a view object reads or renders, once warmed.
    pub(super) fn view_texture<'a>(
        &'a self,
        view: u64,
        state: &'a D3d11State,
    ) -> Option<&'a Texture> {
        let resource = state.view(view)?.resource;
        match &state.resource(resource)?.swap_chain {
            Some(backing) => backing_texture(backing),
            None => self.views.get(&view),
        }
    }

    /// The Metal texture holding a resource's texels, once uploaded.
    pub(super) fn resource_texture<'a>(
        &'a self,
        resource: u64,
        state: &'a D3d11State,
    ) -> Option<&'a Texture> {
        match &state.resource(resource)?.swap_chain {
            Some(backing) => backing_texture(backing),
            None => self.textures.get(&resource).map(Arc::as_ref),
        }
    }

    /// Whether `object` has a texture on the GPU.
    pub(crate) fn holds_texture(&self, object: u64) -> bool {
        self.textures.contains_key(&object)
    }

    /// Whether `object` has a buffer or texture on the GPU.
    pub(crate) fn holds(&self, object: u64) -> bool {
        self.holds_texture(object) || self.buffers.contains_key(&object)
    }

    /// Drop what was cached for released objects. Metal keeps whatever a
    /// running command buffer still uses.
    pub(crate) fn evict(&mut self, retired: &[u64]) {
        if retired.is_empty() {
            return;
        }
        for object in retired {
            self.buffers.remove(object);
            self.textures.remove(object);
            self.views.remove(object);
            self.compute.remove(object);
        }
        let gone = |object: &u64| retired.contains(object);
        let live = |key: &PipelineKey| {
            ![key.vertex_shader, key.pixel_shader, key.input_layout]
                .iter()
                .any(gone)
        };
        self.pipelines.retain(|key, _| live(key));
        self.geometry_render.retain(|key, _| live(key));
        self.tessellation_render.retain(|key, _| live(key));
        self.vertex_variants
            .retain(|(shader, layout), _| !gone(shader) && !gone(layout));
        self.geometry_plans.retain(|key, _| !key.names(retired));
        self.geometry_kernels.retain(|key, _| !key.names(retired));
        self.tessellation_plans.retain(|key, _| !key.names(retired));
        self.tessellation_domain_plans
            .retain(|key, _| !key.names(retired));
        self.tessellation_kernels
            .retain(|key, _| !key.names(retired));
        self.tessellation_compute
            .retain(|key, _| !key.names(retired));
    }

    /// The bytes `record`'s mirror would hold, read back from the GPU.
    ///
    /// Waits for the copy, and through it for every submission that wrote the
    /// resource: Metal orders command buffers of one queue by the resources they
    /// share.
    pub(crate) fn read_back(
        &self,
        object: u64,
        record: &ResourceRecord,
    ) -> Result<Vec<u8>, String> {
        let mut bytes = vec![0_u8; record.total_bytes()];
        let length = u64::try_from(bytes.len()).unwrap_or(0);
        let staging = Buffer::new(self.device.device(), length.max(1), BufferStorage::Shared)
            .map_err(|error| format!("readback buffer: {error}"))?;
        let command_buffer = self
            .device
            .queue()
            .command_buffer()
            .map_err(|error| format!("readback command buffer: {error}"))?;
        let encoder = blit::begin(&command_buffer).map_err(|error| format!("readback: {error}"))?;
        if let Some(cached) = self.buffers.get(&object) {
            encoder
                .copy_buffer_to_buffer(&cached.buffer, 0, &staging, 0, length)
                .map_err(|error| format!("buffer readback: {error}"))?;
        } else if let Some(texture) = self.textures.get(&object) {
            for (offset, pitches, region) in subresources(record) {
                encoder
                    .download_region(texture, &region, &staging, offset, pitches)
                    .map_err(|error| format!("texture readback: {error}"))?;
            }
        } else {
            return Err("the GPU copy is gone".to_string());
        }
        encoder.end();
        let committed = command_buffer.commit();
        stats::add_command_buffer();
        committed.wait_until_completed();
        if let Some(error) = committed.error() {
            return Err(format!("readback: {error}"));
        }
        staging
            .read_bytes(0, &mut bytes)
            .map_err(|error| format!("readback: {error}"))?;
        Ok(bytes)
    }

    /// The GPU buffer for a guest buffer, re-uploaded when its bytes moved.
    fn upload_buffer(&mut self, object: u64, state: &D3d11State) -> Result<(), String> {
        let Some(record) = state.resource(object) else {
            return Ok(());
        };
        if record.kind != ResourceKind::Buffer {
            return Ok(());
        }
        let want = record.current();
        if let Some(cached) = self.buffers.get(&object)
            && (record.gpu_newer
                || (cached.version == record.version
                    && covering(&cached.valid, &want) == cached.valid))
        {
            self.keep_until_done(object);
            return Ok(());
        }
        let failed = |error| format!("buffer {object:#x} upload: {error}");
        // Within a generation the guest only adds bytes no draw reads yet, so
        // they go into the buffer earlier draws use.
        let reused = self.buffers.remove(&object).filter(|cached| {
            cached.generation == record.generation && host_len(want.end) <= cached.buffer.len()
        });
        let mut cached = match reused {
            Some(mut cached) => {
                if cached.version != record.version {
                    cached.valid = 0..0;
                }
                cached
            }
            None => CachedBuffer {
                buffer: self.spare_buffer(record, want.end).map_err(failed)?,
                version: 0,
                generation: record.generation,
                valid: 0..0,
            },
        };
        for part in missing(&cached.valid, &want) {
            let bytes = record.bytes.get(part.clone()).unwrap_or(&[]);
            cached
                .buffer
                .write_bytes(host_len(part.start), bytes)
                .map_err(failed)?;
        }
        cached.version = record.version;
        cached.valid = covering(&cached.valid, &want);
        self.buffers.insert(object, cached);
        self.keep_until_done(object);
        Ok(())
    }

    /// A buffer for `used` bytes of `record` that no submission still reads.
    ///
    /// A dynamic buffer gets room for the bytes in use rather than for all it
    /// could hold: guests map megabytes to draw a few vertices.
    fn spare_buffer(
        &mut self,
        record: &ResourceRecord,
        used: usize,
    ) -> safe_metal::error::Result<Arc<Buffer>> {
        // Metal refuses a zero-length buffer; the placeholder stands in and a
        // fetch from it reports an out-of-bounds draw instead of a crash.
        let len = if record.block.newer {
            used.next_power_of_two().clamp(
                MIN_DYNAMIC_BYTES,
                record.total_bytes().max(MIN_DYNAMIC_BYTES),
            )
        } else {
            used.max(16)
        };
        if len <= MAX_SPARE_BYTES {
            let spares = self.spares.entry(len).or_default();
            if let Some(spare) = spares.iter().find(|spare| Arc::strong_count(spare) == 1) {
                return Ok(Arc::clone(spare));
            }
            let buffer = Buffer::new(self.device.device(), host_len(len), BufferStorage::Shared)?;
            let buffer = Arc::new(buffer);
            spares.push(Arc::clone(&buffer));
            return Ok(buffer);
        }
        Buffer::new(self.device.device(), host_len(len), BufferStorage::Shared).map(Arc::new)
    }

    /// Keep `object`'s buffer from being written again until the GPU is done
    /// with the submission being built.
    fn keep_until_done(&mut self, object: u64) {
        if let Some(cached) = self.buffers.get(&object)
            && cached.buffer.len() <= host_len(MAX_SPARE_BYTES)
        {
            self.in_use.push(Arc::clone(&cached.buffer));
        }
    }

    /// Create the GPU copy of a guest texture, filled from its mirror.
    ///
    /// Only the first use does anything: from then on the GPU copy is what
    /// commands read and write, and CPU writes reach it as commands.
    fn upload_texture(&mut self, object: u64, state: &D3d11State) -> Result<(), String> {
        let Some(record) = state.resource(object) else {
            return Ok(());
        };
        if record.kind == ResourceKind::Buffer
            || record.swap_chain.is_some()
            || self.textures.contains_key(&object)
        {
            // A backbuffer's texels are the target's; nothing to upload.
            return Ok(());
        }
        let Some(format) = resource_format(record.format, record.bind) else {
            return Ok(());
        };
        let samples = record.samples();
        let kind = match record.kind {
            ResourceKind::Texture1D if record.array_size > 1 => TextureType::D1Array,
            ResourceKind::Texture1D => TextureType::D1,
            ResourceKind::Texture3D => TextureType::D3,
            _ if samples > 1 => TextureType::D2Multisample,
            _ if record.array_size > 1 => TextureType::D2Array,
            _ => TextureType::D2,
        };
        let one_dimensional = record.kind == ResourceKind::Texture1D;
        // Metal's 1D textures have one mip and are never attachments.
        let (mips, usage) = if one_dimensional {
            (
                1,
                TextureUsage::SHADER_READ | TextureUsage::PIXEL_FORMAT_VIEW,
            )
        } else {
            (record.mip_levels, texture_usage(record.bind, format))
        };
        // Metal refuses shared storage for a multisample texture, and a depth
        // texture gains nothing from it.
        let storage = if samples > 1 || format.is_depth() {
            TextureStorage::Private
        } else {
            TextureStorage::Shared
        };
        let descriptor = TextureDescriptor::new(record.width, record.height, format)
            .with_texture_type(kind)
            .with_depth(record.depth)
            .with_array_length(record.array_size)
            .with_mip_levels(mips)
            .with_sample_count(samples)
            .with_storage_mode(storage)
            .with_usage(usage);
        let texture = Texture::new(self.device.device(), &descriptor)
            .map_err(|error| format!("texture {object:#x} creation: {error}"))?;
        // The two planes of a depth-stencil texture have no buffer layout, and
        // the samples of a multisample one cannot be written from the CPU.
        if samples == 1 && !(format.is_depth() && format.has_stencil()) && !record.bytes.is_empty()
        {
            self.seed_texture(&texture, record)
                .map_err(|error| format!("texture {object:#x} upload: {error}"))?;
        }
        self.textures.insert(object, Arc::new(texture));
        Ok(())
    }

    /// Fill a new texture from `record`'s mirror, ahead of the commands that use
    /// it.
    fn seed_texture(&self, texture: &Texture, record: &ResourceRecord) -> Result<(), String> {
        let source = Buffer::with_data(self.device.device(), &record.bytes, BufferStorage::Shared)
            .map_err(|error| error.to_string())?;
        let command_buffer = self
            .device
            .queue()
            .command_buffer()
            .map_err(|error| error.to_string())?;
        let encoder = blit::begin(&command_buffer).map_err(|error| error.to_string())?;
        for (offset, pitches, region) in subresources(record) {
            if region.mip < texture.mip_levels() {
                encoder
                    .upload_region(&source, offset, pitches, texture, &region)
                    .map_err(|error| error.to_string())?;
            }
        }
        encoder.end();
        let _committed = command_buffer.commit();
        stats::add_command_buffer();
        Ok(())
    }

    /// The colour views a draw renders into: the bound ones up to the first gap,
    /// because a Metal pass numbers its attachments without any.
    pub(super) fn color_views<'a>(
        &'a self,
        bindings: &Bindings,
        state: &'a D3d11State,
    ) -> impl Iterator<Item = &'a Texture> {
        bindings
            .render_targets
            .clone()
            .into_iter()
            .take(MAX_RENDER_TARGETS)
            .map_while(move |view| self.view_texture(view, state))
    }

    /// The formats and sample count of what a draw renders into, or `None` when
    /// it has no attachment at all.
    pub(super) fn attachments(
        &self,
        bindings: &Bindings,
        state: &D3d11State,
    ) -> Option<Attachments> {
        let mut attachments = Attachments::default();
        let depth = bindings
            .depth_stencil
            .and_then(|view| self.view_texture(view, state));
        for (slot, texture) in attachments
            .colors
            .iter_mut()
            .zip(self.color_views(bindings, state))
        {
            *slot = Some(texture.pixel_format());
            attachments.samples = texture.sample_count();
        }
        if let Some(depth) = depth {
            attachments.depth = Some(depth.pixel_format());
            attachments.samples = depth.sample_count();
        }
        (attachments.samples != 0).then_some(attachments)
    }

    /// The `PipelineKey` a draw resolves to, or `None` when the draw cannot
    /// reach Metal (no vertex shader, or nothing to render into).
    pub(crate) fn pipeline_key(
        &self,
        bindings: &Bindings,
        state: &D3d11State,
    ) -> Option<PipelineKey> {
        Some(PipelineKey {
            vertex_shader: bindings.shaders[0]?,
            pixel_shader: bindings.shaders[1].unwrap_or(0),
            input_layout: bindings.input_layout.unwrap_or(0),
            attachments: self.attachments(bindings, state)?,
            blend: blend_state(bindings, state),
            topology: topology_class(bindings.topology),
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
        // A shader the front end refused makes the draw a no-op rather than a
        // wrong picture; the refusal was logged where it happened. No pixel
        // shader at all is a depth-only draw.
        let Some(vertex_program) = &vertex.program else {
            return Ok(());
        };
        let pixel_program = match key.pixel_shader {
            0 => None,
            shader => match state
                .shader(shader)
                .and_then(|record| record.program.as_ref())
            {
                Some(program) => Some(program),
                None => return Ok(()),
            },
        };
        // One library per stage: each translated program carries its own copy of
        // the prelude, so handing both to one `MTLLibrary` would redefine its
        // helper types. A descriptor's functions may come from different
        // libraries, and each `MTLFunction` keeps its library alive.
        let source = self.vertex_source(&key, vertex_program, state)?;
        let input = self.vertex_descriptor(&key, state)?;
        let shared = SharedPipelineKey {
            vertex: source,
            pixel: pixel_program
                .map(|program| pixel_source(program, &key))
                .transpose()?,
            input: input.clone(),
            state: PipelineKey {
                vertex_shader: 0,
                pixel_shader: 0,
                input_layout: 0,
                strides: Vec::new(),
                ..key.clone()
            },
        };
        let mut pipelines = SHARED_PIPELINES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pipeline) = pipelines.get(&shared) {
            self.pipelines.insert(key, pipeline.clone());
            return Ok(());
        }
        let vertex_library = libraries::library(&shared.vertex)
            .map_err(|error| format!("vertex shader compile: {error}"))?;
        let vertex_function = stage_function(&vertex_library, FunctionKind::Vertex)?;
        let pixel_function = shared
            .pixel
            .as_ref()
            .map(|source| {
                let library = libraries::library(source)
                    .map_err(|error| format!("pixel shader compile: {error}"))?;
                stage_function(&library, FunctionKind::Fragment)
            })
            .transpose()?;
        let mut descriptor = render_pipeline_descriptor(vertex_function, pixel_function, &key);
        if let Some(input) = input {
            descriptor = descriptor.with_vertex_descriptor(input);
        }
        let pipeline = RenderPipelineState::new(self.device.device(), &descriptor)
            .map_err(|error| format!("render pipeline: {error}"))?;
        stats::add_pipeline();
        pipelines.insert(shared, pipeline.clone());
        self.pipelines.insert(key, pipeline);
        Ok(())
    }

    /// The vertex MSL a draw compiles: the shader's own translation, or a
    /// re-lowering whose inputs are declared in the input layout's element
    /// types.
    ///
    /// D3D11 builds the Metal vertex descriptor from the input layout alone,
    /// so the MSL input must be declared in the type a fetch produces — but
    /// the shader's input signature may declare another type, which is legal:
    /// a D3D11 GPU converts the fetched value numerically (`uint` 5 reaches a
    /// `float` input as `5.0`). The re-lowering ([`super::state::ShaderRecord`]
    /// keeps the IR it lowers from) declares the fetch's type and lets the
    /// conversion happen in-shader, and is cached per `(shader, layout)` pair.
    fn vertex_source(
        &mut self,
        key: &PipelineKey,
        program: &TranslatedShader,
        state: &D3d11State,
    ) -> Result<String, String> {
        let elements = state.input_layout(key.input_layout).unwrap_or(&[]);
        let overrides = input_type_overrides(program, elements);
        if overrides.is_empty() {
            return Ok(program.msl_source.clone());
        }
        let cache_key = (key.vertex_shader, key.input_layout);
        if let Some(variant) = self.vertex_variants.get(&cache_key) {
            return Ok(variant.msl_source.clone());
        }
        let mut module = program.module.clone();
        for (register, component) in overrides {
            for input in module.inputs.iter_mut().filter(|input| {
                input.register == register && matches!(input.slot, SignatureSlot::Location(_))
            }) {
                input.buffer = component;
            }
        }
        let variant = crate::gpu::shader::to_naga::translate(&module, &TranslateOptions::default())
            .map_err(|error| format!("vertex shader re-lowering for its input layout: {error}"))?;
        let source = variant.msl_source.clone();
        self.vertex_variants.insert(cache_key, variant);
        Ok(source)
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
    ///
    /// A draw whose input layout or vertex buffers are unbound still draws in
    /// D3D11 — the fetches read zeros — so the shader's inputs are declared on
    /// the zero placeholder rather than left undeclared, which Metal refuses
    /// the whole pipeline for.
    fn vertex_descriptor(
        &self,
        key: &PipelineKey,
        state: &D3d11State,
    ) -> Result<Option<VertexDescriptor>, String> {
        let Some(vertex) = state.shader(key.vertex_shader) else {
            return Ok(None);
        };
        let Some(program) = vertex.program.as_ref() else {
            return Ok(None);
        };
        let mut inputs: Vec<&crate::gpu::shader::SignatureParam> = program
            .inputs
            .iter()
            .filter(|input| matches!(input.slot, crate::gpu::shader::SignatureSlot::Location(_)))
            .collect();
        inputs.sort_by_key(|input| input.register);
        let Some(highest) = inputs.last().map(|input| input.register) else {
            return Ok(None);
        };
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
            return Ok(None);
        };
        let elements = state.input_layout(key.input_layout).unwrap_or(&[]);
        if elements.is_empty() || key.strides.is_empty() {
            let placeholder = u64::from(stream_index(0));
            let mut descriptor =
                VertexDescriptor::new().with_layout(VertexBufferLayout::new(placeholder, 16));
            let bound = inputs.iter().map(|input| {
                let format = match input.components {
                    1 => VertexFormat::Float1,
                    2 => VertexFormat::Float2,
                    3 => VertexFormat::Float3,
                    _ => VertexFormat::Float4,
                };
                (input.register, VertexAttribute::new(format, 0, placeholder))
            });
            let Some(attributes) = positional_attributes(bound, count) else {
                return Ok(None);
            };
            for attribute in attributes {
                descriptor = descriptor.with_attribute(attribute);
            }
            return Ok(Some(descriptor));
        }
        let mut bound = Vec::with_capacity(inputs.len());
        for input in inputs {
            let Some(element) = elements.iter().find(|element| {
                element.index == input.semantic_index
                    && element.semantic.eq_ignore_ascii_case(&input.semantic)
            }) else {
                return Err(format!(
                    "vertex input {}{}: the shader reads a register the input layout does not declare",
                    input.semantic, input.semantic_index
                ));
            };
            let Some(format) = vertex_format(element.format) else {
                return Err(format!(
                    "vertex input {}{}: DXGI format {} has no Metal vertex format",
                    element.semantic, element.index, element.format
                ));
            };
            bound.push((
                input.register,
                element.slot,
                VertexAttribute::new(
                    format,
                    u64::from(element.offset),
                    u64::from(stream_index(element.slot)),
                ),
            ));
        }
        let Some(attributes) = positional_attributes(
            bound
                .iter()
                .map(|(register, _, attribute)| (*register, *attribute)),
            count,
        ) else {
            return Ok(None);
        };
        // A layout only for the buffers the attributes actually fetch from: a
        // vertex buffer the guest bound on a slot no element uses has no
        // fetch, and Metal aborts a descriptor that keeps a layout's stride
        // with no attribute pointing at it.
        let mut descriptor = VertexDescriptor::new();
        let mut laid_out: Vec<u32> = Vec::new();
        for (_, slot, _) in &bound {
            if laid_out.contains(slot) {
                continue;
            }
            laid_out.push(*slot);
            let stride = key
                .strides
                .iter()
                .find(|(bound_slot, _)| bound_slot == slot)
                .map(|(_, stride)| *stride)
                .unwrap_or(0);
            let element = elements.iter().find(|element| element.slot == *slot);
            let per_instance = element.is_some_and(|element| element.per_instance);
            let rate = element.map_or(1, |element| element.step_rate.max(1));
            let index = u64::from(stream_index(*slot));
            descriptor = descriptor.with_layout(if stride == 0 {
                // One value for the whole draw, which Metal still wants a
                // stride for: any that covers the slot's elements.
                let reach = elements
                    .iter()
                    .filter(|element| element.slot == *slot)
                    .filter_map(|element| {
                        let size = vertex_format(element.format)?.size();
                        Some(u64::from(element.offset).saturating_add(size))
                    })
                    .max()
                    .unwrap_or(16);
                VertexBufferLayout::constant(index, reach.next_multiple_of(4))
            } else if per_instance {
                VertexBufferLayout::per_instance(index, u64::from(stride), u64::from(rate))
            } else {
                VertexBufferLayout::new(index, u64::from(stride))
            });
        }
        for attribute in attributes {
            descriptor = descriptor.with_attribute(attribute);
        }
        Ok(Some(descriptor))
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
        let library = libraries::library(&program.msl_source)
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
    pub(crate) fn bound_texture<'a>(&'a self, view: u64, state: &'a D3d11State) -> &'a Texture {
        self.view_texture(view, state).unwrap_or(&self.white)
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
            // A disabled test passes every fragment and writes none.
            let compare = if desc.depth_enable {
                super::formats::compare_function(desc.depth_func)
            } else {
                CompareFunction::Always
            };
            let mut descriptor = DepthStencilDescriptor::new()
                .with_depth_compare(compare)
                .with_depth_write(desc.depth_enable && desc.depth_write);
            if desc.stencil_enable {
                descriptor = descriptor
                    .with_front_stencil(stencil_descriptor(desc.front, desc.stencil_masks))
                    .with_back_stencil(stencil_descriptor(desc.back, desc.stencil_masks));
            }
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

/// The blend state a draw uses, or D3D11's default.
/// The pixel MSL a draw compiles: the shader's own translation, or one whose two
/// outputs feed the blending of a single target.
fn pixel_source(program: &TranslatedShader, key: &PipelineKey) -> Result<String, String> {
    if !key.blend.is_dual_source() || program.module.outputs.len() != 2 {
        return Ok(program.msl_source.clone());
    }
    let mut module = program.module.clone();
    module.dual_source = true;
    crate::gpu::shader::to_naga::translate(&module, &TranslateOptions::default())
        .map(|variant| variant.msl_source)
        .map_err(|error| format!("pixel shader re-lowering for dual-source blending: {error}"))
}

pub(super) fn blend_state(bindings: &Bindings, state: &D3d11State) -> BlendDesc {
    match bindings.blend_state.and_then(|object| state.state(object)) {
        Some(StateDesc::Blend(desc)) => *desc,
        _ => BlendDesc::default(),
    }
}

/// The depth-stencil state a draw uses: D3D11's default when none is bound, and
/// no test at all without a depth view.
pub(super) fn depth_stencil_state(bindings: &Bindings, state: &D3d11State) -> DepthStencilDesc {
    if bindings.depth_stencil.is_none() {
        return DepthStencilDesc {
            depth_enable: false,
            ..DepthStencilDesc::default()
        };
    }
    match bindings
        .depth_stencil_state
        .and_then(|object| state.state(object))
    {
        Some(StateDesc::DepthStencil(desc)) => *desc,
        _ => DepthStencilDesc::default(),
    }
}

/// The texture behind a swap chain backbuffer.
fn backing_texture(backing: &SwapChainBacking) -> Option<&Texture> {
    backing
        .target
        .surface_texture(usize::try_from(backing.buffer).ok()?)
}

/// `(mirror offset, (row, plane) pitches, region)` of every subresource, in the
/// layout a resource's mirror has.
fn subresources(record: &ResourceRecord) -> impl Iterator<Item = (u64, (u64, u64), TextureRegion)> {
    let count = record.mip_levels.saturating_mul(record.array_size);
    (0..count).filter_map(move |sub| {
        let region = record.region(sub, None)?;
        let (offset, _) = record.subresource_range(sub)?;
        let (row, plane) = record.region_pitches(&region);
        Some((
            u64::try_from(offset).ok()?,
            (u64::from(row), u64::from(plane)),
            region,
        ))
    })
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
