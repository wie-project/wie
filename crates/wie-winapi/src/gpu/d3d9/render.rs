//! The D3D9 GPU renderer: one command buffer and one render encoder per frame
//! per target, pipelines compiled from Metal shading language, and the GPU-side
//! resource caches.
//!
//! # One pass per frame
//!
//! D3D9 state is per-draw, but unlike the WebGPU model this backend can change
//! blend, depth and scissor state *inside* a pass (`set_pipeline`,
//! `set_depth_stencil_state` and `set_scissor` are encoder calls). So a frame is
//! recorded as one list of commands and replayed into a single render pass, which
//! is what makes a game's two thousand draws a frame one encoder instead of two
//! thousand: the wgpu version of this module opened a pass, a command buffer and
//! a submit per draw.
//!
//! The list is *replayed at the frame's boundary* (Present, a readback, a fall
//! back to the CPU renderer) rather than recorded into a live encoder as it is
//! enqueued, because a live encoder borrows its command buffer for as long as it
//! lives and a frame spans many guest API calls that each re-enter the device
//! state. What reaches Metal is identical: one pass, in enqueue order. Two
//! consequences are worth naming, since they are the reason the list exists:
//!
//! - the pass's colour load action is known before the first draw, so a frame's
//!   leading `Clear(NULL, …)` becomes the load-op clear and costs nothing extra;
//!   a clear that arrives *after* the frame started drawing becomes geometry
//!   ([`crate::gpu::solid`]);
//! - a mid-frame `Clear(D3DCLEAR_ZBUFFER)` cannot be a load action either, so it
//!   splits the frame into a second pass in the same command buffer — the depth
//!   value has to be exactly right for the draws that follow it.
//!
//! # Buffers, textures, uniforms
//!
//! - **Per-draw bytes go through the frame's ring** (`safe_metal::ring`): the
//!   `Draw*UP` vertex stream, the index list every draw needs, and the uniform
//!   block. Nothing allocates per draw.
//! - **Guest buffers and textures are cached on the GPU by object**, keyed with
//!   the version their `Unlock` bumps. A draw reading an unchanged object pays a
//!   hash lookup. A draw whose object moved is written in place when no frame is
//!   in flight, and read out of the ring for that frame otherwise — writing into
//!   a buffer a committed frame still reads is the data race the crate documents
//!   as the caller's to avoid.
//! - **The uniform block rides the ring at buffer slot
//!   [`msl::UNIFORM_BUFFER_INDEX`]**, above Metal's vertex-buffer slots. Its size
//!   follows the pipeline: 128 bytes of fixed-function state, or 4,864 with the
//!   constant files. A fixed-function draw therefore writes 128 bytes, not 4 KB,
//!   and the generated shader declares exactly the struct it reads.
//!
//! # The depth attachment
//!
//! The pass always carries depth and every pipeline declares the depth format,
//! because one pass is shared by every draw in the frame and a pipeline's
//! declared formats must match the pass's attachments. D3D9's own rule is
//! preserved by the *state*, not by the attachment: a device with no depth
//! surface bound resolves `depth.test`/`depth.write` to false, which becomes
//! `compare = Always`, `write = false` — no depth effect, one store a frame for a
//! buffer the guest cannot observe. Deciding at flush instead would need a second
//! pipeline flavour per key and buy one avoided store.

use std::collections::HashMap;
use std::sync::Arc;

use safe_metal::buffer::{Buffer, StorageMode as BufferStorage};
use safe_metal::command::{CommandBuffer, FrameSlot, FramesInFlight};
use safe_metal::depth_stencil::{CompareFunction, DepthStencilDescriptor, DepthStencilState};
use safe_metal::library::{CompileOptions, Library};
use safe_metal::pipeline::{
    BlendFactor, BlendOperation, BlendState as PipelineBlendState,
    ColorAttachment as PipelineColorAttachment, ColorWriteMask, PrimitiveTopology,
    RenderPipelineDescriptor, RenderPipelineState, VertexAttribute, VertexBufferLayout,
    VertexDescriptor, VertexFormat,
};
use safe_metal::render::{
    ColorAttachment as PassColorAttachment, ColorLoad, DepthAttachment, DepthLoad, IndexRange,
    IndexType, PrimitiveType, RenderEncoder, RenderPassDescriptor, StoreAction, begin,
};
use safe_metal::ring::{RingAlloc, RingBuffer};
use safe_metal::sampler::{AddressMode, Filter, MipFilter, SamplerDescriptor, SamplerState};
use safe_metal::texture::{
    StorageMode as TextureStorage, Texture, TextureDescriptor, TextureUsage,
};

use super::msl;
use super::state::{
    BlendState, DrawState, PipelineKey, SamplerState as StageSampler, ShaderConstants, Transform,
};
use super::wgsl::{self, Programs};
use crate::d3d9_render::{
    D3DBLEND_DESTALPHA, D3DBLEND_DESTCOLOR, D3DBLEND_INVDESTALPHA, D3DBLEND_INVDESTCOLOR,
    D3DBLEND_INVSRCALPHA, D3DBLEND_INVSRCCOLOR, D3DBLEND_SRCALPHA, D3DBLEND_SRCCOLOR,
    D3DBLEND_ZERO, D3DBLENDOP_REVSUBTRACT, D3DBLENDOP_SUBTRACT, D3DCMP_EQUAL, D3DCMP_GREATER,
    D3DCMP_GREATEREQUAL, D3DCMP_LESS, D3DCMP_LESSEQUAL, D3DCMP_NEVER, D3DCMP_NOTEQUAL,
    D3DTEXF_LINEAR, FvfLayout,
};
use crate::d3d9_shader::PS_SAMPLER_COUNT;
use crate::gdi32::IRect;
use crate::gpu::solid::SolidFill;
use crate::gpu::{GpuDevice, RenderTarget, TARGET_FORMAT, stats};

/// A depth attachment starts at D3D9's initial value (`1.0` = far).
pub(crate) const DEPTH_INITIAL: f32 = 1.0;

/// The depth format the GPU path tests against.
///
/// `Depth32Float` is float-exact, which is what the CPU renderer's `f32` depth
/// buffer compares; a packed 24-bit format would quantise where the CPU does not.
const DEPTH_FORMAT: safe_metal::texture::PixelFormat =
    safe_metal::texture::PixelFormat::Depth32Float;

/// The size of the fixed-function prefix of the uniform block (see
/// `wgsl::UNIFORMS`): matrices, viewport-derived values, fog and the alpha
/// reference, up to the constant files.
const FF_UNIFORM_BYTES: u64 = 128;

/// The uniform block's size when a programmable stage is bound: the 128-byte
/// prefix and the constant files (`vs_c` 256×16, `ps_c` 256×16, `vs_i` 16×16 and
/// `vs_b` 4×16).
const UNIFORM_BYTES: u64 = FF_UNIFORM_BYTES + 256 * 16 + 256 * 16 + 16 * 16 + 4 * 16;

/// Where the constant files start, in the uniform block's byte layout.
const VS_CONST_OFFSET: usize = FF_UNIFORM_BYTES as usize;
const PS_CONST_OFFSET: usize = VS_CONST_OFFSET + 256 * 16;
const VS_INT_OFFSET: usize = PS_CONST_OFFSET + 256 * 16;
const VS_BOOL_OFFSET: usize = VS_INT_OFFSET + 16 * 16;

/// Bytes per frame region in the ring.
///
/// Measured against the draw-throughput fixture (2,000 draws a frame, each with a
/// 128-byte uniform block, 6 index words and — for the 1,600 `Draw*UP` quads —
/// 112 vertex bytes): a little under 600 KB. 4 MB leaves room for a large
/// `Draw*UP` mesh without growing the ring; three frames in flight is 12 MB of
/// shared memory.
const RING_BYTES_PER_FRAME: u64 = 4 * 1024 * 1024;

/// Alignment Metal requires of a constant-buffer argument offset.
const CONSTANT_ALIGN: u64 = 256;

/// How many cached pipelines/textures/samplers are kept before the caches are
/// dropped wholesale.
///
/// A bound rather than an LRU: the caches exist to make repeated draws cheap, and
/// a guest that sweeps thousands of distinct state combinations is better served
/// by recompiling than by an unbounded device-level leak.
const CACHE_LIMIT: usize = 256;

/// The vertex attribute layout of one draw: what the pipeline's vertex
/// descriptor says, and therefore part of the pipeline key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct VertexLayout {
    /// `SetStreamSource`/`Draw*UP` stride in bytes.
    pub stride: u32,
    /// `D3DFVF_XYZRHW` (a `Float4` position) or `D3DFVF_XYZ` (`Float3`).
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
    /// coordinates, so the offsets follow from those flags.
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

    /// The vertex descriptor this layout describes: attribute 0 is the position,
    /// then the optional colour and UV set, in Metal's `[[attribute(n)]]` order.
    ///
    /// # Errors
    ///
    /// The stride is zero, which is not a vertex layout at all.
    fn descriptor(self) -> Result<VertexDescriptor, String> {
        if self.stride == 0 {
            return Err("a vertex stream with no stride".to_string());
        }
        let position_format = if self.pre_transformed {
            VertexFormat::Float4
        } else {
            VertexFormat::Float3
        };
        let mut descriptor = VertexDescriptor::new()
            .with_attribute(VertexAttribute::new(position_format, 0, 0))
            .with_layout(VertexBufferLayout::new(0, u64::from(self.stride)));
        if let Some(offset) = self.color_offset {
            descriptor = descriptor.with_attribute(VertexAttribute::new(
                // A guest `D3DCOLOR` is `0xAARRGGBB`, whose bytes are `B,G,R,A`.
                VertexFormat::UChar4NormalizedBgra,
                u64::from(offset),
                0,
            ));
        }
        if let Some(offset) = self.uv_offset {
            descriptor = descriptor.with_attribute(VertexAttribute::new(
                VertexFormat::Float2,
                u64::from(offset),
                0,
            ));
        }
        Ok(descriptor)
    }
}

/// Where a draw's vertex bytes live: an object cached on the GPU, or the frame's
/// ring.
#[derive(Debug, Clone, Copy)]
pub(crate) enum VertexSource<'a> {
    /// Guest bytes with no object behind them (`Draw*UP`).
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
    pub sampler: StageSampler,
}

/// One draw's GPU work, as the renderer receives it.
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
    pub depth_surface: u64,
}

/// The pipeline cache key: the state key, the vertex layout, and whether a
/// programmable stage is bound (which decides the uniform block's size, and so
/// the shader the pipeline compiles).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct PipelineCacheKey {
    key: PipelineKey,
    layout: VertexLayout,
    programmable: bool,
}

/// Where a replay binds a draw's vertex stream.
#[derive(Debug, Clone, Copy)]
enum VertexBind {
    /// The frame ring at this byte offset.
    Ring(u64),
    /// A cached guest buffer, bound from offset 0.
    Guest(u64),
}

/// The index list a draw reads from the frame ring.
#[derive(Debug, Clone, Copy)]
struct IndexBind {
    /// Byte offset of the list inside the ring.
    offset: u64,
    /// Number of indices.
    count: u32,
    /// The vertex range the list names, for the draw's bounds check.
    range: IndexRange,
}

/// One enqueued draw: everything the replay needs, with no borrow of the guest.
#[derive(Debug, Clone, Copy)]
struct QueuedDraw {
    key: PipelineCacheKey,
    /// The depth/stencil state the draw needs (`(D3DRS_ZFUNC, ZWRITEENABLE)`).
    depth_state: (u32, bool),
    /// Where the uniform block landed in the ring.
    uniform: RingAlloc,
    /// The vertex stream.
    vertex: VertexBind,
    /// The index list.
    indices: IndexBind,
    /// The guest texture handle bound to each sampler slot (`0` = none).
    textures: [u64; PS_SAMPLER_COUNT],
    /// Each slot's sampling state.
    samplers: [StageSampler; PS_SAMPLER_COUNT],
    /// Viewport `(x, y, width, height)` in pixels.
    viewport: (f32, f32, f32, f32),
    /// The `MinZ..MaxZ` depth range.
    depth_range: (f32, f32),
    /// The scissor rect.
    scissor: (u32, u32, u32, u32),
}

/// One command of a frame, replayed in order.
#[derive(Debug)]
enum Command {
    /// A whole-target clear: the pass's load action when it is the frame's first
    /// command, a full-target quad fill otherwise.
    ClearAll { color: u32 },
    /// A rect-list clear: always geometry, because a load action cannot be
    /// scissored to a guest's rect list.
    ClearRects { color: u32, rects: Vec<IRect> },
    /// `Clear(D3DCLEAR_ZBUFFER)`: the depth load action at the head of a frame, a
    /// pass split otherwise.
    ClearDepth { value: f32 },
    /// One draw.
    Draw(Box<QueuedDraw>),
}

/// The frame being built: the acquired slot, its surface, and its command list.
struct Frame {
    slot: FrameSlot,
    /// The surface (rotation slot) this frame draws into — the same index, so a
    /// surface is handed out only once the frame that used it has finished.
    surface: usize,
    commands: Vec<Command>,
    /// Ring bytes handed out so far, for the per-frame counter.
    ring_bytes: u64,
    /// Which guest buffer versions are already in this frame's ring:
    /// `(handle, version) → ring offset`.
    ring_buffers: HashMap<(u64, u64), u64>,
}

/// A guest buffer object's GPU copy.
struct CachedBuffer {
    buffer: Buffer,
    /// The guest version this copy holds.
    version: u64,
    /// The byte length the copy was created with.
    len: u64,
}

/// A guest texture object's GPU copy.
struct CachedTexture {
    texture: Texture,
    /// The guest version this copy holds.
    version: u64,
}

/// The D3D9 GPU renderer: one per device, on the process-wide GPU device.
pub(crate) struct Renderer {
    device: Arc<GpuDevice>,
    frames: FramesInFlight,
    ring: RingBuffer,
    /// A 1×1 transparent-black texture, bound to every sampler slot the draw has
    /// no texture for: sampling it returns exactly the transparent black the CPU
    /// sampler returns for an unbound stage.
    placeholder: Texture,
    solid: SolidFill,
    pipelines: HashMap<PipelineCacheKey, RenderPipelineState>,
    depth_states: HashMap<(u32, bool), DepthStencilState>,
    samplers: HashMap<StageSampler, SamplerState>,
    textures: HashMap<u64, CachedTexture>,
    vertex_buffers: HashMap<u64, CachedBuffer>,
    frame: Option<Frame>,
}

impl std::fmt::Debug for Renderer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Renderer")
            .field("pipelines", &self.pipelines.len())
            .field("textures", &self.textures.len())
            .field("vertex_buffers", &self.vertex_buffers.len())
            .field("samplers", &self.samplers.len())
            .field(
                "queued_commands",
                &self.frame.as_ref().map_or(0, |frame| frame.commands.len()),
            )
            .finish()
    }
}

impl Renderer {
    /// Build the renderer on `device`.
    ///
    /// # Errors
    ///
    /// The frame pacing, the ring, the placeholder texture or the fill pipeline
    /// could not be created. The caller then leaves the device on the CPU path.
    pub(crate) fn new(device: Arc<GpuDevice>) -> Result<Self, String> {
        let frames = FramesInFlight::new(crate::gpu::FRAMES_IN_FLIGHT)
            .map_err(|error| format!("frames in flight: {error}"))?;
        let ring = RingBuffer::new(
            device.device(),
            RING_BYTES_PER_FRAME,
            crate::gpu::FRAMES_IN_FLIGHT,
        )
        .map_err(|error| format!("frame ring: {error}"))?;
        let placeholder = create_placeholder(device.device())?;
        let solid = SolidFill::new(device.device(), DEPTH_FORMAT)
            .map_err(|error| format!("colour-fill pipeline: {error}"))?;
        Ok(Self {
            device,
            frames,
            ring,
            placeholder,
            solid,
            pipelines: HashMap::new(),
            depth_states: HashMap::new(),
            samplers: HashMap::new(),
            textures: HashMap::new(),
            vertex_buffers: HashMap::new(),
            frame: None,
        })
    }
}

impl Renderer {
    /// The frame being built, acquiring a slot (and its surface) on first use.
    ///
    /// The slot comes from [`FramesInFlight`], which hands one out only once the
    /// frame that last used it has finished on the GPU — so `slot.index()` is
    /// also the rotation index of the surface this frame draws into, and a
    /// surface can never be rendered into while the compositor may still show
    /// it.
    fn ensure_frame(&mut self) -> Result<(), String> {
        if self.frame.is_some() {
            return Ok(());
        }
        let slot = self.frames.acquire();
        let surface = slot.index();
        self.ring
            .begin_frame(&slot)
            .map_err(|error| format!("frame ring: {error}"))?;
        self.frame = Some(Frame {
            slot,
            surface,
            commands: Vec::new(),
            ring_bytes: 0,
            ring_buffers: HashMap::new(),
        });
        Ok(())
    }

    /// Append `command` to the frame's list.
    fn push(&mut self, command: Command) -> Result<(), String> {
        self.ensure_frame()?;
        let Some(frame) = self.frame.as_mut() else {
            return Err("the frame was not created".to_string());
        };
        frame.commands.push(command);
        Ok(())
    }

    /// Enqueue a colour clear (an empty `rects` slice = the whole target).
    ///
    /// A whole-target clear that arrives before the frame has drawn anything
    /// becomes the pass's load action; one that arrives later becomes a
    /// full-target quad, because the pixels already in the attachment have to
    /// survive. The rect form is always geometry: a load action cannot be
    /// scissored.
    ///
    /// # Errors
    ///
    /// The frame could not be started (no free slot, ring failure). The caller
    /// keeps the CPU path for this frame.
    pub(crate) fn clear(&mut self, color: u32, rects: &[IRect]) -> Result<(), String> {
        let command = if rects.is_empty() {
            Command::ClearAll { color }
        } else {
            Command::ClearRects {
                color,
                rects: rects.to_vec(),
            }
        };
        self.push(command)
    }

    /// Enqueue a depth clear (`Clear(D3DCLEAR_ZBUFFER)`).
    ///
    /// # Errors
    ///
    /// As [`Renderer::clear`].
    pub(crate) fn clear_depth(&mut self, value: f32) -> Result<(), String> {
        self.push(Command::ClearDepth { value })
    }

    /// Enqueue one draw.
    ///
    /// Everything that can fail happens here, before the frame grows: the
    /// pipeline is compiled, the uniform block and the index list are written to
    /// the ring, and the guest's buffer and textures are brought up to date.
    ///
    /// # Errors
    ///
    /// A pipeline Metal refused, a ring that cannot fit the draw, or a resource
    /// the GPU path cannot represent. Any of them means "this frame cannot be
    /// drawn on the GPU": the caller falls the device back to the CPU renderer
    /// rather than dropping the draw.
    pub(crate) fn draw(
        &mut self,
        target: &RenderTarget,
        call: &DrawCall<'_>,
    ) -> Result<(), String> {
        if call.indices.is_empty() {
            return Ok(());
        }
        let (target_width, target_height) = (target.width(), target.height());
        let Some(scissor) = scissor_for(&call.state, target_width, target_height) else {
            return Ok(());
        };
        let (viewport, depth_range) = viewport_for(&call.state, target_width, target_height);
        // A newly bound depth-stencil surface starts from D3D9's initial value,
        // not from the previous surface's depths.
        if call.depth_surface != 0 && target.take_depth_surface_change(call.depth_surface) {
            self.clear_depth(DEPTH_INITIAL)?;
        }
        let programmable = call.vertex_body.is_some() || call.pixel_body.is_some();
        let key = PipelineCacheKey {
            key: call.key,
            layout: call.layout,
            programmable,
        };
        self.ensure_frame()?;
        self.pipeline(&key, call.vertex_body, call.pixel_body)?;
        let depth_state = (call.key.depth_func, call.key.depth_write);
        self.depth_state(depth_state)?;
        let uniform = self.uniforms(call, programmable)?;
        let vertex = self.vertex(&call.vertex)?;
        let mut samplers = [StageSampler::placeholder(); PS_SAMPLER_COUNT];
        let mut textures = [0_u64; PS_SAMPLER_COUNT];
        for (slot, texture) in call.textures.iter().enumerate() {
            let Some(texture) = texture else {
                continue;
            };
            self.upload_texture(*texture)?;
            if let Some(item) = textures.get_mut(slot) {
                *item = texture.handle;
            }
            if let Some(item) = samplers.get_mut(slot) {
                *item = texture.sampler;
            }
        }
        for sampler in samplers {
            self.sampler(sampler)?;
        }
        let indices = self.indices(call.indices)?;
        self.push(Command::Draw(Box::new(QueuedDraw {
            key,
            depth_state,
            uniform,
            vertex,
            indices,
            textures,
            samplers,
            viewport,
            depth_range,
            scissor,
        })))
    }

    // ── caches ─────────────────────────────────────────────────────────────

    /// The pipeline for `key`, compiled on first use.
    fn pipeline(
        &mut self,
        key: &PipelineCacheKey,
        vertex_body: Option<&str>,
        pixel_body: Option<&str>,
    ) -> Result<(), String> {
        if self.pipelines.contains_key(key) {
            return Ok(());
        }
        let pipeline = self.compile_pipeline(key, vertex_body, pixel_body)?;
        if self.pipelines.len() >= CACHE_LIMIT {
            self.pipelines.clear();
        }
        self.pipelines.insert(*key, pipeline);
        stats::add_pipeline();
        Ok(())
    }

    /// Compile one pipeline: generated WGSL, translated to Metal shading
    /// language, then the vertex layout and fixed-function state on top.
    fn compile_pipeline(
        &self,
        key: &PipelineCacheKey,
        vertex_body: Option<&str>,
        pixel_body: Option<&str>,
    ) -> Result<RenderPipelineState, String> {
        let programs = Programs {
            vertex: vertex_body,
            pixel: pixel_body,
        };
        let source = wgsl::source(&key.key, &key.layout, &programs, key.programmable);
        let translated = msl::translate(&source)?;
        let device = self.device.device();
        let library = Library::from_source(device, &translated.source, &CompileOptions::default())
            .map_err(|error| format!("Metal compiled the generated shader: {error}"))?;
        let vertex_function = library
            .function(&translated.vertex_function)
            .map_err(|error| format!("vertex entry point: {error}"))?;
        let fragment_function = library
            .function(&translated.fragment_function)
            .map_err(|error| format!("fragment entry point: {error}"))?;
        let mut descriptor = RenderPipelineDescriptor::new(vertex_function)
            .with_fragment_function(fragment_function)
            .with_vertex_descriptor(key.layout.descriptor()?)
            .with_primitive_topology(PrimitiveTopology::Triangle)
            .with_depth_format(DEPTH_FORMAT);
        let mut target = PipelineColorAttachment::new(TARGET_FORMAT)
            // The target stays 0RGB like the CPU backbuffer: the fragment alpha
            // feeds blending, it is never stored.
            .with_write_mask(ColorWriteMask::RED | ColorWriteMask::GREEN | ColorWriteMask::BLUE);
        if let Some(blend) = blend_state(key.key.blend) {
            target = target.with_blending(blend);
        }
        descriptor = descriptor.with_color_attachment(0, target);
        RenderPipelineState::new(device, &descriptor)
            .map_err(|error| format!("render pipeline: {error}"))
    }

    /// The depth/stencil state for `(D3DRS_ZFUNC, ZWRITEENABLE)`.
    fn depth_state(&mut self, key: (u32, bool)) -> Result<(), String> {
        if self.depth_states.contains_key(&key) {
            return Ok(());
        }
        let (func, write) = key;
        let descriptor = DepthStencilDescriptor::new()
            .with_depth_compare(compare_function(func))
            .with_depth_write(write);
        let state = DepthStencilState::new(self.device.device(), &descriptor)
            .map_err(|error| format!("depth/stencil state: {error}"))?;
        if self.depth_states.len() >= CACHE_LIMIT {
            self.depth_states.clear();
        }
        self.depth_states.insert(key, state);
        Ok(())
    }

    /// The sampler for one stage's sampling state.
    fn sampler(&mut self, key: StageSampler) -> Result<(), String> {
        if self.samplers.contains_key(&key) {
            return Ok(());
        }
        let address = |mode: u32| {
            if super::state::address_wraps(mode) {
                AddressMode::Repeat
            } else {
                AddressMode::ClampToEdge
            }
        };
        let filter = |mode: u32| {
            if mode == D3DTEXF_LINEAR {
                Filter::Linear
            } else {
                Filter::Nearest
            }
        };
        let descriptor = SamplerDescriptor::new()
            .with_address_mode_uvw(
                address(key.address_u),
                address(key.address_v),
                AddressMode::ClampToEdge,
            )
            .with_mag_filter(filter(key.mag_filter))
            .with_min_filter(filter(key.min_filter))
            .with_mip_filter(if key.mip_filter == D3DTEXF_LINEAR {
                MipFilter::Linear
            } else {
                MipFilter::Nearest
            })
            // The CPU renderer clamps the LOD into the chain it has; the sampler
            // does the same rather than sampling a missing level.
            .with_lod_range(0.0, 32.0);
        let sampler = SamplerState::new(self.device.device(), &descriptor)
            .map_err(|error| format!("sampler: {error}"))?;
        if self.samplers.len() >= CACHE_LIMIT {
            self.samplers.clear();
        }
        self.samplers.insert(key, sampler);
        Ok(())
    }

    /// Write the uniform block into the frame's ring and describe where it went.
    ///
    /// A fixed-function draw writes the 128-byte prefix only, because the shader
    /// generated for such a pipeline declares a struct of exactly that size.
    fn uniforms(&mut self, call: &DrawCall<'_>, programmable: bool) -> Result<RingAlloc, String> {
        let bytes = uniform_bytes(&call.state, call.constants, programmable);
        let alloc = self
            .ring
            .alloc(bytes.as_slice(), CONSTANT_ALIGN)
            .map_err(|error| format!("uniform ring allocation: {error}"))?;
        self.note_ring_bytes(alloc.len);
        Ok(alloc)
    }

    /// Make `source`'s bytes readable at a vertex slot and describe the binding.
    fn vertex(&mut self, source: &VertexSource<'_>) -> Result<VertexBind, String> {
        let (handle, version, bytes) = match *source {
            VertexSource::Transient(bytes) => {
                let alloc = self
                    .ring
                    .alloc(bytes, 4)
                    .map_err(|error| format!("vertex ring allocation: {error}"))?;
                self.note_ring_bytes(alloc.len);
                return Ok(VertexBind::Ring(alloc.offset));
            }
            VertexSource::Buffer {
                handle,
                version,
                bytes,
            } => (handle, version, bytes),
        };
        let len = u64::try_from(bytes.len()).map_err(|_| "vertex buffer is too large")?;
        let reusable = self
            .vertex_buffers
            .get(&handle)
            .is_some_and(|cached| cached.version == version && cached.len == len);
        if reusable {
            return Ok(VertexBind::Guest(handle));
        }
        // The buffer moved. Writing into the GPU copy a committed frame still
        // reads is a data race, so it is only reused when nothing is in flight;
        // otherwise this frame reads the new bytes out of the ring, and the
        // cached copy is refreshed on a later frame that finds the GPU idle.
        if self.frames.available() == self.frames.max() {
            let needs_new = self
                .vertex_buffers
                .get(&handle)
                .is_none_or(|cached| cached.buffer.len() < len);
            if needs_new {
                let buffer = Buffer::with_data(self.device.device(), bytes, BufferStorage::Shared)
                    .map_err(|error| format!("vertex buffer: {error}"))?;
                if self.vertex_buffers.len() >= CACHE_LIMIT {
                    self.vertex_buffers.clear();
                }
                self.vertex_buffers.insert(
                    handle,
                    CachedBuffer {
                        buffer,
                        version,
                        len,
                    },
                );
            } else if let Some(cached) = self.vertex_buffers.get_mut(&handle) {
                cached
                    .buffer
                    .write(0, bytes)
                    .map_err(|error| format!("vertex buffer write: {error}"))?;
                cached.version = version;
            }
            return Ok(VertexBind::Guest(handle));
        }
        // Busy: copy the buffer into this frame's ring once, and let every draw
        // of the same version read that copy.
        let key = (handle, version);
        if let Some(offset) = self
            .frame
            .as_ref()
            .and_then(|frame| frame.ring_buffers.get(&key).copied())
        {
            return Ok(VertexBind::Ring(offset));
        }
        let alloc = self
            .ring
            .alloc(bytes, 4)
            .map_err(|error| format!("vertex ring allocation: {error}"))?;
        self.note_ring_bytes(alloc.len);
        if let Some(frame) = self.frame.as_mut() {
            frame.ring_buffers.insert(key, alloc.offset);
        }
        Ok(VertexBind::Ring(alloc.offset))
    }

    /// Upload a draw's index list into the ring.
    ///
    /// `alloc_indices_u32` uploads the list and returns the vertex range for
    /// exactly those bytes, which is what lets the draw be bounds-checked without
    /// re-reading the list (and without `IndexRange::from_raw`, the crate's one
    /// `unsafe` constructor).
    fn indices(&mut self, indices: &[u32]) -> Result<IndexBind, String> {
        let (alloc, range) = self
            .ring
            .alloc_indices_u32(indices)
            .map_err(|error| format!("index ring allocation: {error}"))?;
        self.note_ring_bytes(alloc.len);
        Ok(IndexBind {
            offset: alloc.offset,
            count: u32::try_from(indices.len()).unwrap_or(u32::MAX),
            range,
        })
    }

    /// Account ring bytes against the frame.
    fn note_ring_bytes(&mut self, bytes: u64) {
        if let Some(frame) = self.frame.as_mut() {
            frame.ring_bytes = frame.ring_bytes.saturating_add(bytes);
        }
    }

    /// Make a guest texture's texels readable on the GPU, uploading when its
    /// version moved.
    fn upload_texture(&mut self, upload: TextureUpload<'_>) -> Result<(), String> {
        let unchanged = self
            .textures
            .get(&upload.handle)
            .is_some_and(|cached| cached.version == upload.version);
        if unchanged {
            return Ok(());
        }
        let level0 = upload.levels.first().ok_or("texture has no levels")?;
        if level0.width == 0 || level0.height == 0 {
            return Err("texture has no area".to_string());
        }
        let limit = self.device.max_texture_size_2d();
        if level0.width > limit || level0.height > limit {
            return Err("texture exceeds the device limit".to_string());
        }
        let level_count = u32::try_from(upload.levels.len()).unwrap_or(1).max(1);
        // Re-writing the texels of a texture a committed frame samples is the
        // same data race as a buffer write, so a moved texture gets a fresh
        // allocation unless the GPU is idle.
        let can_rewrite = self.textures.get(&upload.handle).is_some_and(|cached| {
            cached.texture.width() == level0.width && cached.texture.mip_levels() == level_count
        }) && self.frames.available() == self.frames.max();
        if !can_rewrite {
            let texture = Texture::new(
                self.device.device(),
                &TextureDescriptor::new(level0.width, level0.height, TARGET_FORMAT)
                    .with_mip_levels(level_count)
                    .with_storage_mode(TextureStorage::Shared)
                    .with_usage(TextureUsage::SHADER_READ),
            )
            .map_err(|error| format!("stage texture: {error}"))?;
            if self.textures.len() >= CACHE_LIMIT {
                self.textures.clear();
            }
            self.textures.insert(
                upload.handle,
                CachedTexture {
                    texture,
                    version: upload.version,
                },
            );
        }
        let Some(cached) = self.textures.get_mut(&upload.handle) else {
            return Err("the texture cache lost the entry it just built".to_string());
        };
        for (level, source) in upload.levels.iter().enumerate() {
            if source.width == 0 || source.height == 0 {
                continue;
            }
            let mut bytes = Vec::with_capacity(source.pixels.len().saturating_mul(4));
            for pixel in source.pixels {
                bytes.extend_from_slice(&pixel.to_ne_bytes());
            }
            cached
                .texture
                .replace_region(
                    u32::try_from(level).unwrap_or(0),
                    0,
                    0,
                    source.width,
                    source.height,
                    &bytes,
                    source.width.saturating_mul(4),
                )
                .map_err(|error| format!("stage texture upload: {error}"))?;
        }
        cached.version = upload.version;
        Ok(())
    }
}

impl Renderer {
    /// Finish the frame: replay its command list into one command buffer and
    /// commit it.
    ///
    /// Called at every boundary — `Present`, a readback, a fall back to the CPU
    /// renderer, a render-target change — and a no-op when nothing was drawn.
    ///
    /// The completion handler is what makes the surface publishable: it records
    /// which surface finished, so the presenter
    /// ([`RenderTarget::presented_surface`]) can only ever hand the compositor a
    /// surface the GPU is done with.
    ///
    /// # Errors
    ///
    /// Metal refused the command buffer or an encoder, the target lost a
    /// surface, or the commit failed. The caller falls the device back to the CPU
    /// renderer.
    pub(crate) fn flush(&mut self, target: &Arc<RenderTarget>) -> Result<(), String> {
        let Some(frame) = self.frame.take() else {
            return Ok(());
        };
        if frame.commands.is_empty() {
            // Nothing was drawn: the slot is released without a submission.
            return Ok(());
        }
        let surface_index = frame.surface;
        let Some(surface) = target.surface_texture(surface_index) else {
            return Err(format!("the target has no surface {surface_index}"));
        };
        let Some(depth) = target.depth_texture(surface_index) else {
            return Err(format!("the target has no depth texture {surface_index}"));
        };
        // The clears at the head of the frame become the pass's load actions: a
        // load action is decided when a pass opens and covers the whole
        // attachment, which is exactly what a `Clear(NULL, …)` at the start of a
        // frame is. `Clear(TARGET | ZBUFFER)` enqueues two commands, so both are
        // consumed here — one each, in either order, and only while nothing has
        // been drawn yet.
        let mut color_load = ColorLoad::Load;
        let mut depth_load = DepthLoad::Load;
        let mut head = 0;
        let mut color_taken = false;
        let mut depth_taken = false;
        while let Some(command) = frame.commands.get(head) {
            match command {
                Command::ClearAll { color } if !color_taken => {
                    color_load = color_value(*color);
                    color_taken = true;
                    head += 1;
                }
                Command::ClearDepth { value } if !depth_taken => {
                    depth_load = DepthLoad::Clear(*value);
                    depth_taken = true;
                    head += 1;
                }
                _ => break,
            }
        }
        if !depth_taken && target.claim_depth_initial_clear(surface_index) {
            // A surface's first frame starts at D3D9's initial `1.0`, not at
            // whatever undefined memory the attachment holds.
            depth_load = DepthLoad::Clear(DEPTH_INITIAL);
        }
        let commands = frame.commands.get(head..).unwrap_or(&[]);

        let command_buffer = self
            .device
            .queue()
            .command_buffer()
            .map_err(|error| format!("command buffer: {error}"))?;
        let mut encoder: Option<RenderEncoder<'_>> = None;
        for command in commands {
            match command {
                // A clear beyond the head is geometry: the pixels already in the
                // attachment have to survive it.
                Command::ClearAll { color } => {
                    let width = target.width();
                    let height = target.height();
                    open_if_needed(
                        &mut encoder,
                        &command_buffer,
                        surface,
                        depth,
                        &mut color_load,
                        &mut depth_load,
                    )?;
                    let Some(encoder) = encoder.as_mut() else {
                        return Err("the render encoder was not opened".to_string());
                    };
                    let rect = IRect {
                        left: 0,
                        top: 0,
                        right: i32::try_from(width).unwrap_or(i32::MAX),
                        bottom: i32::try_from(height).unwrap_or(i32::MAX),
                    };
                    self.solid
                        .fill_rects(encoder, &[rect], width, height, *color, true)
                        .map_err(|error| format!("clear fill: {error}"))?;
                }
                Command::ClearRects { color, rects } => {
                    let width = target.width();
                    let height = target.height();
                    open_if_needed(
                        &mut encoder,
                        &command_buffer,
                        surface,
                        depth,
                        &mut color_load,
                        &mut depth_load,
                    )?;
                    let Some(encoder) = encoder.as_mut() else {
                        return Err("the render encoder was not opened".to_string());
                    };
                    self.solid
                        .fill_rects(encoder, rects, width, height, *color, true)
                        .map_err(|error| format!("rect clear fill: {error}"))?;
                }
                Command::ClearDepth { value } => {
                    // Mid-frame: the value has to be exactly right for the draws
                    // that follow, and a load action is decided when a pass opens
                    // — so close this pass and open another in the same command
                    // buffer. Before the first pass has opened there is nothing
                    // to split: the pending colour load action still applies to
                    // the pass the next draw opens, so it is left alone (a clear
                    // of the depth surface the guest just rebound arrives here,
                    // ahead of the frame's first draw).
                    if let Some(encoder) = encoder.take() {
                        report(encoder.end());
                        color_load = ColorLoad::Load;
                    }
                    depth_load = DepthLoad::Clear(*value);
                }
                Command::Draw(draw) => {
                    open_if_needed(
                        &mut encoder,
                        &command_buffer,
                        surface,
                        depth,
                        &mut color_load,
                        &mut depth_load,
                    )?;
                    let Some(encoder) = encoder.as_mut() else {
                        return Err("the render encoder was not opened".to_string());
                    };
                    self.replay_draw(encoder, draw)?;
                }
            }
        }
        if let Some(encoder) = encoder.take() {
            report(encoder.end());
        }
        // The encoder's claim on the command buffer ends with it; `commit`
        // consumes the buffer, so the borrow has to be provably over.
        drop(encoder);
        let ring_bytes = frame.ring_bytes;
        target.frame_started();
        // The handler runs on a Metal-owned thread after the GPU finishes and
        // only records which surface is safe to publish.
        let published = Arc::clone(target);
        command_buffer.add_completed_handler(move |status| {
            published.finish_frame(status.is_terminal().then_some(surface_index));
        });
        let mut slot = frame.slot;
        slot.signal_on_completion(&command_buffer);
        let committed = command_buffer.commit();
        stats::add_command_buffer();
        stats::add_frame(ring_bytes);
        if let Some(error) = committed.error() {
            // A commit can still fail (a lost device); report it instead of
            // leaving the presenter waiting for a completion that never comes.
            target.finish_frame(None);
            return Err(format!("frame commit: {error}"));
        }
        Ok(())
    }

    /// Bind one draw's resources and issue it.
    fn replay_draw(
        &self,
        encoder: &mut RenderEncoder<'_>,
        draw: &QueuedDraw,
    ) -> Result<(), String> {
        let Some(pipeline) = self.pipelines.get(&draw.key) else {
            return Err("the pipeline cache lost an entry mid-frame".to_string());
        };
        encoder
            .set_pipeline(pipeline)
            .map_err(|error| format!("bind pipeline: {error}"))?;
        let Some(depth_state) = self.depth_states.get(&draw.depth_state) else {
            return Err("the depth-state cache lost an entry mid-frame".to_string());
        };
        encoder
            .set_depth_stencil_state(depth_state)
            .map_err(|error| format!("bind depth state: {error}"))?;
        encoder
            .set_viewport(
                f64::from(draw.viewport.0),
                f64::from(draw.viewport.1),
                f64::from(draw.viewport.2),
                f64::from(draw.viewport.3),
                f64::from(draw.depth_range.0),
                f64::from(draw.depth_range.1),
            )
            .map_err(|error| format!("set viewport: {error}"))?;
        encoder
            .set_scissor(
                draw.scissor.0,
                draw.scissor.1,
                draw.scissor.2,
                draw.scissor.3,
            )
            .map_err(|error| format!("set scissor: {error}"))?;
        // The uniform block, in both stages: the generated shader declares one
        // `var<uniform>` and either stage may read it.
        let ring = self.ring.buffer();
        encoder
            .set_vertex_buffer(msl::UNIFORM_BUFFER_INDEX, ring, draw.uniform.offset)
            .map_err(|error| format!("bind uniform block: {error}"))?;
        encoder
            .set_fragment_buffer(msl::UNIFORM_BUFFER_INDEX, ring, draw.uniform.offset)
            .map_err(|error| format!("bind uniform block: {error}"))?;
        match draw.vertex {
            VertexBind::Ring(offset) => {
                encoder
                    .set_vertex_buffer(0, ring, offset)
                    .map_err(|error| format!("bind ring vertices: {error}"))?;
            }
            VertexBind::Guest(handle) => {
                let Some(cached) = self.vertex_buffers.get(&handle) else {
                    return Err("the vertex-buffer cache lost an entry mid-frame".to_string());
                };
                encoder
                    .set_vertex_buffer(0, &cached.buffer, 0)
                    .map_err(|error| format!("bind vertex buffer: {error}"))?;
            }
        }
        for (slot, handle) in draw.textures.iter().enumerate() {
            let slot_index = u32::try_from(slot).unwrap_or(0);
            let texture = match self.textures.get(handle) {
                Some(cached) if *handle != 0 => &cached.texture,
                _ => &self.placeholder,
            };
            encoder
                .set_fragment_texture(msl::TEXTURE_BASE_INDEX.saturating_add(slot_index), texture)
                .map_err(|error| format!("bind texture {slot}: {error}"))?;
            let Some(sampler) = draw
                .samplers
                .get(slot)
                .and_then(|key| self.samplers.get(key))
            else {
                return Err(format!("the sampler cache lost slot {slot}"));
            };
            encoder
                .set_fragment_sampler(msl::SAMPLER_BASE_INDEX.saturating_add(slot_index), sampler)
                .map_err(|error| format!("bind sampler {slot}: {error}"))?;
        }
        encoder
            .draw_indexed_primitives(
                PrimitiveType::Triangle,
                draw.indices.count,
                IndexType::U32,
                ring,
                draw.indices.offset,
                draw.indices.range,
                1,
                0,
                0,
            )
            .map_err(|error| format!("draw: {error}"))?;
        Ok(())
    }
}

/// Open the frame's pass if no encoder holds it, with the pending load actions.
///
/// The pending loads become `Load` afterwards: a pass that follows one in the
/// same frame keeps whatever the earlier pass wrote.
fn open_if_needed<'a>(
    encoder: &mut Option<RenderEncoder<'a>>,
    command_buffer: &'a CommandBuffer,
    surface: &Texture,
    depth: &Texture,
    color_load: &mut ColorLoad,
    depth_load: &mut DepthLoad,
) -> Result<(), String> {
    if encoder.is_some() {
        return Ok(());
    }
    let mut pass = RenderPassDescriptor::new();
    pass.push_color(PassColorAttachment::new(surface).with_load(*color_load))
        .map_err(|error| format!("colour attachment: {error}"))?;
    pass.set_depth(
        DepthAttachment::new(depth)
            .with_load(*depth_load)
            .with_store(StoreAction::Store),
    );
    *color_load = ColorLoad::Load;
    *depth_load = DepthLoad::Load;
    let opened = begin(command_buffer, &pass).map_err(|error| format!("render pass: {error}"))?;
    *encoder = Some(opened);
    Ok(())
}

/// Fold one encoder's statistics into the process counters.
fn report(stats_value: safe_metal::render::EncoderStats) {
    stats::add_encoder(
        u64::from(stats_value.draws),
        u64::from(stats_value.pipeline_switches),
        u64::from(stats_value.redundant_skipped),
    );
}

/// The `BlendState` for a key's D3D9 factors.
///
/// `DESTALPHA`/`INVDESTALPHA` become `DestinationAlpha`/`OneMinusDestinationAlpha`
/// only where the CPU renderer also reads the destination alpha — for a 0RGB
/// target there is none, so the CPU blend stage resolves those two factors to
/// `Zero`/`One` (`blend::blend_factor`) and the GPU does the same here. The
/// target's alpha is never written, so reading it would be just as constant;
/// mapping it keeps the factors' meaning identical on both paths.
fn blend_state(blend: Option<BlendState>) -> Option<PipelineBlendState> {
    let blend = blend?;
    Some(PipelineBlendState {
        src_rgb: blend_factor(blend.src),
        dst_rgb: blend_factor(blend.dst),
        rgb_op: blend_operation(blend.op),
        src_alpha: blend_factor(blend.src),
        dst_alpha: blend_factor(blend.dst),
        alpha_op: blend_operation(blend.op),
    })
}

/// One `D3DBLEND_*` factor as a Metal blend factor.
fn blend_factor(factor: u32) -> BlendFactor {
    match factor {
        D3DBLEND_SRCCOLOR => BlendFactor::SourceColor,
        D3DBLEND_INVSRCCOLOR => BlendFactor::OneMinusSourceColor,
        D3DBLEND_SRCALPHA => BlendFactor::SourceAlpha,
        D3DBLEND_INVSRCALPHA => BlendFactor::OneMinusSourceAlpha,
        D3DBLEND_DESTCOLOR => BlendFactor::DestinationColor,
        D3DBLEND_INVDESTCOLOR => BlendFactor::OneMinusDestinationColor,
        D3DBLEND_INVDESTALPHA => BlendFactor::DestinationAlpha,
        D3DBLEND_DESTALPHA => BlendFactor::One,
        D3DBLEND_ZERO => BlendFactor::Zero,
        // D3DBLEND_ONE and every folded unknown factor.
        _ => BlendFactor::One,
    }
}

/// One `D3DBLENDOP_*` as a Metal blend operation.
fn blend_operation(op: u32) -> BlendOperation {
    match op {
        D3DBLENDOP_SUBTRACT => BlendOperation::Subtract,
        D3DBLENDOP_REVSUBTRACT => BlendOperation::ReverseSubtract,
        // `D3DBLENDOP_ADD` and the folded unknown ops.
        _ => BlendOperation::Add,
    }
}

/// One `D3DCMP_*` as a Metal compare function.
fn compare_function(func: u32) -> CompareFunction {
    match func {
        D3DCMP_NEVER => CompareFunction::Never,
        D3DCMP_LESS => CompareFunction::Less,
        D3DCMP_EQUAL => CompareFunction::Equal,
        D3DCMP_LESSEQUAL => CompareFunction::LessEqual,
        D3DCMP_GREATER => CompareFunction::Greater,
        D3DCMP_NOTEQUAL => CompareFunction::NotEqual,
        D3DCMP_GREATEREQUAL => CompareFunction::GreaterEqual,
        // `D3DCMP_ALWAYS` and every folded unknown function.
        _ => CompareFunction::Always,
    }
}

/// A 0RGB clear colour as a Metal clear value.
fn color_value(color: u32) -> ColorLoad {
    let channel = |shift: u32| {
        let byte = (color >> shift) & 0xFF;
        byte as f32 / 255.0
    };
    // The clear alpha is 1.0: the CPU paths carry 0RGB (alpha masked off) and
    // every consumer either forces alpha opaque or masks it away.
    ColorLoad::Clear {
        red: channel(16),
        green: channel(8),
        blue: channel(0),
        alpha: 1.0,
    }
}

/// The viewport and depth range for a draw.
///
/// `XYZRHW` uses the whole target with a `0..1` depth range because its shader
/// emits NDC itself (the CPU predicate: pixels in, pixels out). A transformed
/// draw uses `D3DVIEWPORT9`, clamped to the target — a viewport outside the
/// attachment is a Metal validation error, and D3D9 requires one inside it.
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
    // A depth range outside `[0, 1]` is clamped: Metal validates it, D3D9 does
    // not.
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

/// The `[f32; 4]` for a 0RGB fog color (`D3DCOLOR_RGB_MASK` applied).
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
/// A fixed-function draw writes only the 128-byte prefix — the shader generated
/// for such a pipeline declares no constant files, so those bytes do not exist
/// rather than being unused.
#[must_use]
fn uniform_bytes(
    state: &DrawState,
    constants: Option<&ShaderConstants>,
    programmable: bool,
) -> Vec<u8> {
    let size = if programmable {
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
    if let Some(constants) = constants.filter(|_| programmable) {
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

/// Write one native-endian `f32` at `offset` (an out-of-range offset is ignored —
/// the block's size is a compile-time constant).
fn put_f32(bytes: &mut [u8], offset: usize, value: f32) {
    put_bytes(bytes, offset, &value.to_ne_bytes());
}

/// Write one native-endian `i32` at `offset`.
fn put_i32(bytes: &mut [u8], offset: usize, value: i32) {
    put_bytes(bytes, offset, &value.to_ne_bytes());
}

/// Write one native-endian `u32` at `offset`.
fn put_u32(bytes: &mut [u8], offset: usize, value: u32) {
    put_bytes(bytes, offset, &value.to_ne_bytes());
}

fn put_bytes(bytes: &mut [u8], offset: usize, value: &[u8]) {
    let end = offset.saturating_add(value.len());
    if let Some(slot) = bytes.get_mut(offset..end) {
        slot.copy_from_slice(value);
    }
}

/// The 1×1 transparent-black placeholder an unbound sampler slot binds.
fn create_placeholder(device: &safe_metal::device::Device) -> Result<Texture, String> {
    let texture = Texture::new(
        device,
        &TextureDescriptor::new(1, 1, TARGET_FORMAT)
            .with_storage_mode(TextureStorage::Shared)
            .with_usage(TextureUsage::SHADER_READ),
    )
    .map_err(|error| format!("placeholder texture: {error}"))?;
    texture
        .replace_region(0, 0, 0, 1, 1, &[0, 0, 0, 0], 4)
        .map_err(|error| format!("placeholder texel: {error}"))?;
    Ok(texture)
}
