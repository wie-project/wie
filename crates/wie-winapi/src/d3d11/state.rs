//! Host-side records for `d3d11.dll`: live COM objects, the resources behind
//! them, and the bound state each context carries.
//!
//! # Why the records are this shape
//!
//! Three consumers read the same objects and none of them may see a different
//! answer:
//!
//! * the `ID3D11Device` handlers allocate and describe them ([`super::device`]);
//! * the `ID3D11DeviceContext` handlers read the *bound* state of a call and
//!   turn it into a command ([`super::context`]);
//! * the GPU replay walks those commands and encodes Metal
//!   ([`super::render`]).
//!
//! So a resource keeps its descriptor *and* its bytes here
//! ([`ResourceRecord::bytes`]): D3D's `Map`/`Unmap` and `UpdateSubresource` are
//! CPU writes into a resource, and the GPU copy is derived from that mirror at
//! replay time. Reading the guest's memory at replay instead would need the CPU
//! engine, which only exists inside a handler.
//!
//! # Commands, not a live encoder
//!
//! A context does not encode Metal as the guest calls it. It records a
//! [`Command`] with the state that call consumed snapshotted into it
//! ([`Bindings`]), and the immediate context submits each command to the GPU as
//! it arrives. A deferred context records into the same list without submitting,
//! which is what makes `ID3D11CommandList` replay (`FinishCommandList` then
//! `ExecuteCommandList`) the *same* path as an immediate draw rather than a
//! second implementation.

use std::sync::Arc;

use foldhash::HashMap;

use crate::gpu::RenderTarget;

use super::render::Renderer;

/// Context stages the binding arrays are indexed by (`VS`, `PS`, `CS`).
///
/// D3D11 has six programmable stages. The geometry stage has its own array
/// ([`StageBindings`]) because the pre-pass that lowers a geometry, hull or
/// domain shader binds it to a *different* pipeline than the draw's vertex
/// stage.
pub(crate) const STAGES: usize = 3;

/// What kind of resource an `ID3D11Resource`-derived object is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResourceKind {
    /// `ID3D11Buffer`.
    Buffer,
    /// `ID3D11Texture1D`.
    Texture1D,
    /// `ID3D11Texture2D`.
    Texture2D,
    /// `ID3D11Texture3D`.
    Texture3D,
}

impl ResourceKind {
    /// The `D3D11_RESOURCE_DIMENSION` value `ID3D11Resource::GetType` reports.
    pub(crate) const fn dimension(self) -> u32 {
        match self {
            Self::Buffer => 1,
            Self::Texture1D => 2,
            Self::Texture2D => 3,
            Self::Texture3D => 4,
        }
    }
}

/// A swap chain backbuffer a texture is a view of, and the target that holds
/// its texels.
///
/// The target is resolved when the guest calls `GetBuffer` (see
/// [`crate::dxgi`]), not at draw time: rendering a frame must not need two
/// pieces of host state borrowed at once, and a stale target is replaced by the
/// next `GetBuffer` rather than silently reused at the wrong size.
#[derive(Debug, Clone)]
pub(crate) struct SwapChainBacking {
    /// The `IDXGISwapChain` the buffer belongs to.
    pub(crate) chain: u64,
    /// `GetBuffer`'s index.
    pub(crate) buffer: u32,
    /// The offscreen target the frame is drawn into and presented from.
    pub(crate) target: Arc<RenderTarget>,
}

/// Where a `Map` handed the guest a writable block.
#[derive(Debug, Clone, Copy)]
pub(crate) struct MappedRange {
    /// Guest VA of the coherent block, reused across maps of this resource.
    pub(crate) guest: u64,
    /// Byte length of the block.
    pub(crate) len: u64,
}

/// One buffer or texture object.
#[derive(Debug, Clone)]
pub(crate) struct ResourceRecord {
    /// Which interface family the object's vtable is.
    pub(crate) kind: ResourceKind,
    /// `DXGI_FORMAT` of the texels (0 / `UNKNOWN` for a raw buffer).
    pub(crate) format: u32,
    /// `D3D11_BIND_*` flags from the description.
    pub(crate) bind: u32,
    /// `D3D11_USAGE` value.
    pub(crate) usage: u32,
    /// `D3D11_CPU_ACCESS_*` flags.
    pub(crate) cpu_access: u32,
    /// Width in texels, or the byte width of a buffer.
    pub(crate) width: u32,
    /// Height in texels (`1` for buffers and 1D textures).
    pub(crate) height: u32,
    /// Depth in texels (`1` unless 3D).
    pub(crate) depth: u32,
    /// Mip levels (`1` for buffers).
    pub(crate) mip_levels: u32,
    /// Array slices (`1` for buffers and 3D textures).
    pub(crate) array_size: u32,
    /// `SampleDesc.Count`.
    pub(crate) sample_count: u32,
    /// `StructureByteStride` for a structured buffer, else `0`.
    pub(crate) byte_stride: u32,
    /// The CPU mirror the GPU copy is uploaded from: tightly packed mip rows,
    /// slice after slice.
    pub(crate) bytes: Vec<u8>,
    /// Bumped by every CPU write, so the GPU copy is re-uploaded exactly once.
    pub(crate) version: u64,
    /// The swap chain backing this texture, when it is a backbuffer.
    pub(crate) swap_chain: Option<SwapChainBacking>,
    /// The map currently handed out, if any.
    pub(crate) mapped: Option<MappedRange>,
}

impl ResourceRecord {
    /// Bytes per texel of `format`, or `None` for a format WIE does not size.
    ///
    /// Only the formats a guest can render to or sample matter here; an
    /// unsupported one makes the resource's CPU mirror empty rather than
    /// mis-sized, which the GPU path reports when it refuses the draw.
    pub(crate) fn bytes_per_pixel(format: u32) -> Option<u32> {
        Some(match format {
            // R32G32B32A32_*.
            2..=4 => 16,
            // R32G32B32_*.
            6..=8 => 12,
            // R16G16B16A16_*, R32G32_*, D32_FLOAT_S8X24_UINT.
            10..=13 | 15..=17 | 19 => 8,
            // R32_FLOAT_X8X24, R10G10B10A2_*, R11G11B10_FLOAT, R8G8B8A8_*,
            // R16G16_*, R32_*, D32/D24 families, B8G8R8A8/B8G8R8X8.
            20..=25 | 27..=31 | 33..=46 | 87..=91 => 4,
            // R16G16B16A16 already covered; R8G8_* and R16_*/D16_UNORM.
            48..=51 | 53..=57 => 2,
            // R8_UNORM/SNORM/UINT and A8_UNORM.
            59..=62 => 1,
            // Anything else is a format whose texel size WIE does not model.
            _ => return None,
        })
    }

    /// Samples per texel: `SampleDesc.Count` for a multisample texture, else 1.
    pub(crate) fn samples(&self) -> u32 {
        if self.kind == ResourceKind::Buffer {
            1
        } else {
            self.sample_count.max(1)
        }
    }

    /// Width of one mip row in bytes, at `mip`.
    ///
    /// A multisample row holds every sample of every texel, in texel order, which
    /// is the layout [`Self::subresource_len`] and the resolve both assume.
    pub(crate) fn row_pitch(&self, mip: u32) -> u32 {
        let width = (self.width >> mip.min(31)).max(1);
        let texel = Self::bytes_per_pixel(self.format).unwrap_or(4);
        width.saturating_mul(texel).saturating_mul(self.samples())
    }

    /// Row pitch a `Map` reports: a buffer's pitch is its whole byte width, a
    /// texture's is one texel row.
    pub(crate) fn map_row_pitch(&self) -> u32 {
        if self.kind == ResourceKind::Buffer {
            self.width
        } else {
            self.row_pitch(0)
        }
    }

    /// Rows in mip `mip`.
    pub(crate) fn row_count(&self, mip: u32) -> u32 {
        match self.kind {
            ResourceKind::Buffer | ResourceKind::Texture1D => 1,
            _ => (self.height >> mip.min(31)).max(1),
        }
    }

    /// Byte offset and length of subresource `sub` inside [`Self::bytes`].
    ///
    /// Subresources are `(slice, mip)`: mip 0 of every slice first, then mip 1
    /// of every slice, which is D3D11's own layout.
    pub(crate) fn subresource_range(&self, sub: u32) -> Option<(usize, usize)> {
        if self.kind == ResourceKind::Buffer {
            // A buffer is one subresource: mip 0, slice 0.
            return (sub == 0).then_some((0, self.bytes.len()));
        }
        let mips = self.mip_levels.max(1);
        let slices = self.array_size.max(1);
        let mip = sub % mips;
        let slice = sub / mips;
        if slice >= slices {
            return None;
        }
        // Offset of `mip` inside one slice is the sum of the lengths of the
        // levels above it; that is the same for every slice, so multiply.
        let mut slice_head = 0_usize;
        for level in 0..mip {
            slice_head = slice_head.saturating_add(self.subresource_len(level)?);
        }
        let per_slice: usize = (0..mips).try_fold(0_usize, |sum, level| {
            sum.checked_add(self.subresource_len(level)?)
        })?;
        let start = per_slice
            .checked_mul(slice as usize)?
            .checked_add(slice_head)?;
        let len = self.subresource_len(mip)?;
        Some((start, len))
    }

    /// Byte length of one mip level of one slice.
    pub(crate) fn subresource_len(&self, mip: u32) -> Option<usize> {
        let pitch = usize::try_from(self.row_pitch(mip)).ok()?;
        let rows = usize::try_from(self.row_count(mip)).ok()?;
        let depth = if self.kind == ResourceKind::Texture3D {
            usize::try_from((self.depth >> mip.min(31)).max(1)).ok()?
        } else {
            1
        };
        pitch.checked_mul(rows)?.checked_mul(depth)
    }

    /// Bytes the CPU mirror needs for the whole resource.
    pub(crate) fn total_bytes(&self) -> usize {
        if self.kind == ResourceKind::Buffer {
            return usize::try_from(self.width).unwrap_or(0);
        }
        let mut total = 0_usize;
        for mip in 0..self.mip_levels.max(1) {
            total = total.saturating_add(self.subresource_len(mip).unwrap_or(0));
        }
        total.saturating_mul(usize::try_from(self.array_size.max(1)).unwrap_or(1))
    }

    /// The mutable byte range of subresource `sub` inside the CPU mirror.
    pub(crate) fn mirror_mut(&mut self, sub: u32) -> Option<&mut [u8]> {
        let (start, len) = self.subresource_range(sub)?;
        self.bytes.get_mut(start..start.checked_add(len)?)
    }

    /// The CPU mirror as the guest's own row-pitched bytes for mip `mip`.
    ///
    /// The mirror is tightly packed; the GPU upload needs `width * 4`-aligned
    /// rows, which is the same thing for every format whose texel divides 4.
    pub(crate) fn mip_bytes(&self, sub: u32) -> Option<&[u8]> {
        let (start, len) = self.subresource_range(sub)?;
        self.bytes.get(start..start.checked_add(len)?)
    }

    /// Bump the version after a CPU write, so the GPU copy is refreshed.
    pub(crate) fn touch(&mut self) {
        self.version = self.version.wrapping_add(1);
    }
}

/// Which resource family a view object is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ViewKind {
    /// `ID3D11ShaderResourceView`.
    ShaderResource,
    /// `ID3D11RenderTargetView`.
    RenderTarget,
    /// `ID3D11DepthStencilView`.
    DepthStencil,
    /// `ID3D11UnorderedAccessView`.
    UnorderedAccess,
}

/// One view object: which resource it names and how.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ViewRecord {
    /// Which family the object's vtable is.
    pub(crate) kind: ViewKind,
    /// The resource the view was created for.
    pub(crate) resource: u64,
    /// `DXGI_FORMAT` of the view (`UNKNOWN` = the resource's own).
    pub(crate) format: u32,
    /// The first mip the view names.
    pub(crate) mip: u32,
}

/// The shader stage a program object is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ShaderKind {
    /// `ID3D11VertexShader`.
    Vertex,
    /// `ID3D11PixelShader`.
    Pixel,
    /// `ID3D11ComputeShader`.
    Compute,
    /// `ID3D11GeometryShader`.
    Geometry,
    /// `ID3D11HullShader`.
    Hull,
    /// `ID3D11DomainShader`.
    Domain,
}

impl ShaderKind {
    /// Whether this stage is emulated by a compute pre-pass rather than run by
    /// Metal directly, and therefore kept as a decoded module until a draw knows
    /// every stage it pairs with.
    pub(crate) const fn is_prepass(self) -> bool {
        matches!(self, Self::Geometry | Self::Hull | Self::Domain)
    }

    /// The [`crate::gpu::shader::ShaderStage`] this object translates as.
    pub(crate) const fn stage(self) -> crate::gpu::shader::ShaderStage {
        match self {
            Self::Vertex => crate::gpu::shader::ShaderStage::Vertex,
            Self::Pixel => crate::gpu::shader::ShaderStage::Pixel,
            Self::Compute => crate::gpu::shader::ShaderStage::Compute,
            Self::Geometry => crate::gpu::shader::ShaderStage::Geometry,
            Self::Hull => crate::gpu::shader::ShaderStage::Hull,
            Self::Domain => crate::gpu::shader::ShaderStage::Domain,
        }
    }
}

/// One `Create*Shader` object: the guest's bytecode and what it translated to.
#[derive(Debug, Clone)]
pub(crate) struct ShaderRecord {
    /// The translated program, or `None` when the front end refused it — which
    /// is logged once at creation and makes every draw using this shader a
    /// no-op rather than a wrong picture.
    pub(crate) program: Option<crate::gpu::shader::TranslatedShader>,
    /// A geometry, hull or domain shader's decoded module, which is `None` for
    /// the stages Metal can run directly and for a pre-pass stage the front end
    /// cannot lower.
    ///
    /// Kept undecoded-into-Metal because these stages cannot be lowered on their
    /// own: the pre-pass needs the stages they pair with, so the translation
    /// happens where they are all known
    /// ([`crate::gpu::shader::geometry`], [`crate::gpu::shader::hull`]).
    pub(crate) module: Option<std::sync::Arc<crate::gpu::shader::ir::ShaderModule>>,
    /// The kernel's threadgroup size for a compute shader (`numthreads`).
    pub(crate) threads_per_group: Option<(u32, u32, u32)>,
}

/// A blend state's parameters, in the guest's own terms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub(crate) struct BlendDesc {
    /// `D3D11_BLEND_DESC::RenderTarget[0].BlendEnable`.
    pub(crate) enable: bool,
    /// `SrcBlend`.
    pub(crate) src_blend: u32,
    /// `DestBlend`.
    pub(crate) dst_blend: u32,
    /// `BlendOp`.
    pub(crate) blend_op: u32,
    /// `SrcBlendAlpha`.
    pub(crate) src_blend_alpha: u32,
    /// `DestBlendAlpha`.
    pub(crate) dst_blend_alpha: u32,
    /// `BlendOpAlpha`.
    pub(crate) blend_op_alpha: u32,
    /// `RenderTargetWriteMask`.
    pub(crate) write_mask: u8,
}

/// A depth-stencil state's parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub(crate) struct DepthStencilDesc {
    /// `DepthEnable`.
    pub(crate) depth_enable: bool,
    /// `DepthWriteMask` (`1` = all).
    pub(crate) depth_write: bool,
    /// `DepthFunc`.
    pub(crate) depth_func: u32,
    /// `StencilEnable`.
    pub(crate) stencil_enable: bool,
}

/// A rasterizer state's parameters.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct RasterizerDesc {
    /// `FillMode` (`2` = solid, `3` = wireframe).
    pub(crate) fill_mode: u32,
    /// `CullMode` (`1` = none, `2` = front, `3` = back).
    pub(crate) cull_mode: u32,
    /// `FrontCounterClockwise`.
    pub(crate) front_counter_clockwise: bool,
    /// `DepthBias`.
    pub(crate) depth_bias: i32,
    /// `SlopeScaledDepthBias`.
    pub(crate) slope_scaled_depth_bias: f32,
    /// `DepthBiasClamp`.
    pub(crate) depth_bias_clamp: f32,
    /// `DepthClipEnable`.
    pub(crate) depth_clip: bool,
    /// `ScissorEnable`.
    pub(crate) scissor_enable: bool,
}

impl Eq for RasterizerDesc {}

impl std::hash::Hash for RasterizerDesc {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.fill_mode.hash(state);
        self.cull_mode.hash(state);
        self.front_counter_clockwise.hash(state);
        self.depth_bias.hash(state);
        self.slope_scaled_depth_bias.to_bits().hash(state);
        self.depth_bias_clamp.to_bits().hash(state);
        self.depth_clip.hash(state);
        self.scissor_enable.hash(state);
    }
}

impl Default for RasterizerDesc {
    /// D3D11's default rasterizer: solid fill, back-face culling, clockwise
    /// front faces, no depth bias.
    fn default() -> Self {
        Self {
            fill_mode: 3,
            cull_mode: 3,
            front_counter_clockwise: false,
            depth_bias: 0,
            slope_scaled_depth_bias: 0.0,
            depth_bias_clamp: 0.0,
            depth_clip: true,
            scissor_enable: false,
        }
    }
}

/// A sampler state's parameters.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) struct SamplerDesc {
    /// `Filter` (`D3D11_FILTER`).
    pub(crate) filter: u32,
    /// `AddressU`.
    pub(crate) address_u: u32,
    /// `AddressV`.
    pub(crate) address_v: u32,
    /// `AddressW`.
    pub(crate) address_w: u32,
    /// `ComparisonFunc`.
    pub(crate) comparison: u32,
    /// `MinLOD`.
    pub(crate) min_lod: f32,
    /// `MaxLOD`.
    pub(crate) max_lod: f32,
    /// `MaxAnisotropy`.
    pub(crate) max_anisotropy: u32,
}

impl Eq for SamplerDesc {}

impl std::hash::Hash for SamplerDesc {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.filter.hash(state);
        self.address_u.hash(state);
        self.address_v.hash(state);
        self.address_w.hash(state);
        self.comparison.hash(state);
        self.min_lod.to_bits().hash(state);
        self.max_lod.to_bits().hash(state);
        self.max_anisotropy.hash(state);
    }
}

impl SamplerDesc {
    /// D3D11's default sampler: point filtering, clamp, no comparison.
    pub(crate) const fn new() -> Self {
        Self {
            filter: 0,
            address_u: 1,
            address_v: 1,
            address_w: 1,
            comparison: 1,
            min_lod: 0.0,
            max_lod: f32::MAX,
            max_anisotropy: 1,
        }
    }
}

/// One `D3D11_INPUT_ELEMENT_DESC` the guest declared.
///
/// The layout is what binds a semantic to a vertex-buffer slot; a pipeline
/// needs it together with the shader's own input signature to say where each
/// attribute comes from, which is why it is kept as elements rather than as one
/// opaque object.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct InputElement {
    /// `SemanticName`, as the guest wrote it (compared case-insensitively).
    pub(crate) semantic: String,
    /// `SemanticIndex`.
    pub(crate) index: u32,
    /// `DXGI_FORMAT` of the element.
    pub(crate) format: u32,
    /// `InputSlot`.
    pub(crate) slot: u32,
    /// `AlignedByteOffset`.
    pub(crate) offset: u32,
    /// `D3D11_INPUT_PER_INSTANCE_DATA` rather than per-vertex.
    pub(crate) per_instance: bool,
    /// `InstanceDataStepRate`.
    pub(crate) step_rate: u32,
}

/// A pipeline state object's parameters, one variant per state family.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum StateDesc {
    /// `ID3D11BlendState`.
    Blend(BlendDesc),
    /// `ID3D11DepthStencilState`.
    DepthStencil(DepthStencilDesc),
    /// `ID3D11RasterizerState`.
    Rasterizer(RasterizerDesc),
    /// `ID3D11SamplerState`.
    Sampler(SamplerDesc),
}

/// One query object: what it measures and what it has answered so far.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct QueryRecord {
    /// `D3D11_QUERY` value.
    pub(crate) kind: u32,
    /// `GetData`'s answer once the query has been consumed.
    pub(crate) data: u64,
}

/// One device object.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DeviceRecord {
    /// `D3D_FEATURE_LEVEL` the device was created at.
    pub(crate) feature_level: u32,
    /// The immediate context's object VA, once it has been handed out.
    pub(crate) immediate_context: u64,
}

/// A viewport, in the guest's own terms.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Viewport {
    /// `TopLeftX`.
    pub(crate) x: f32,
    /// `TopLeftY`.
    pub(crate) y: f32,
    /// `Width`.
    pub(crate) width: f32,
    /// `Height`.
    pub(crate) height: f32,
    /// `MinDepth`.
    pub(crate) min_depth: f32,
    /// `MaxDepth`.
    pub(crate) max_depth: f32,
}

impl Viewport {
    /// The viewport D3D11 starts a context with: the whole target, `0.0..=1.0`.
    pub(crate) const fn new(width: u32, height: u32) -> Self {
        Self {
            x: 0.0,
            y: 0.0,
            width: width as f32,
            height: height as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        }
    }
}

/// A scissor rectangle, in the guest's own terms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Scissor {
    /// `left`.
    pub(crate) left: i32,
    /// `top`.
    pub(crate) top: i32,
    /// `right`.
    pub(crate) right: i32,
    /// `bottom`.
    pub(crate) bottom: i32,
}

/// What one pre-pass stage has bound.
///
/// Separate from the three staged arrays because these stages are not part of
/// the draw's pipeline: the pre-pass runs each as a compute kernel of its own,
/// bound from these slots.
#[derive(Debug, Clone, Default)]
pub(crate) struct StageBindings {
    /// The `*SetShader` object, when one is bound.
    pub(crate) shader: Option<u64>,
    /// `GSSetConstantBuffers`, slot-indexed.
    pub(crate) constant_buffers: Vec<u64>,
    /// `GSSetShaderResources`, slot-indexed.
    pub(crate) shader_resources: Vec<u64>,
    /// `GSSetSamplers`, slot-indexed.
    pub(crate) samplers: Vec<u64>,
}

/// What one draw or dispatch call consumed: the bound state at that moment.
///
/// Snapshotted per call because the guest may rebind before the command is
/// replayed (an `ExecuteCommandList` runs a list recorded earlier), which is
/// exactly the D3D11 contract.
#[derive(Debug, Clone)]
pub(crate) struct Bindings {
    /// Bound render target views, in slot order.
    pub(crate) render_targets: Vec<u64>,
    /// Bound depth-stencil view.
    pub(crate) depth_stencil: Option<u64>,
    /// `IASetInputLayout`.
    pub(crate) input_layout: Option<u64>,
    /// `IASetVertexBuffers`: `(buffer, stride, offset)` per slot.
    pub(crate) vertex_buffers: Vec<(u64, u32, u32)>,
    /// `IASetIndexBuffer`: `(buffer, DXGI_FORMAT, offset)`.
    pub(crate) index_buffer: Option<(u64, u32, u32)>,
    /// The vertex / pixel / compute shader objects.
    pub(crate) shaders: [Option<u64>; STAGES],
    /// The geometry stage's bound state.
    pub(crate) geometry: StageBindings,
    /// The hull stage's bound state.
    pub(crate) hull: StageBindings,
    /// The domain stage's bound state.
    pub(crate) domain: StageBindings,
    /// Constant buffers per stage, slot-indexed.
    pub(crate) constant_buffers: [Vec<u64>; STAGES],
    /// Shader resource views per stage, slot-indexed.
    pub(crate) shader_resources: [Vec<u64>; STAGES],
    /// Samplers per stage, slot-indexed.
    pub(crate) samplers: [Vec<u64>; STAGES],
    /// Unordered access views, slot-indexed.
    pub(crate) unordered_access: Vec<u64>,
    /// Viewports, slot 0 being the one a draw uses.
    pub(crate) viewports: Vec<Viewport>,
    /// The scissor rect, when one is bound.
    pub(crate) scissor: Option<Scissor>,
    /// `OMSetBlendState`'s object and its blend factor.
    pub(crate) blend_state: Option<u64>,
    /// `OMSetBlendState`'s `BlendFactor`.
    pub(crate) blend_factor: [f32; 4],
    /// `OMSetDepthStencilState`'s object.
    pub(crate) depth_stencil_state: Option<u64>,
    /// `RSSetState`'s object.
    pub(crate) rasterizer_state: Option<u64>,
    /// `IASetPrimitiveTopology`.
    pub(crate) topology: u32,
}

impl Default for Bindings {
    fn default() -> Self {
        Self {
            render_targets: Vec::new(),
            depth_stencil: None,
            input_layout: None,
            vertex_buffers: Vec::new(),
            index_buffer: None,
            shaders: [None; STAGES],
            geometry: StageBindings::default(),
            hull: StageBindings::default(),
            domain: StageBindings::default(),
            constant_buffers: std::array::from_fn(|_| Vec::new()),
            shader_resources: std::array::from_fn(|_| Vec::new()),
            samplers: std::array::from_fn(|_| Vec::new()),
            unordered_access: Vec::new(),
            viewports: Vec::new(),
            scissor: None,
            blend_state: None,
            blend_factor: [1.0; 4],
            depth_stencil_state: None,
            rasterizer_state: None,
            topology: 4,
        }
    }
}

/// The shape of a draw call.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DrawArgs {
    /// Vertices to draw (0 for an indexed draw).
    pub(crate) vertex_count: u32,
    /// Instances to draw.
    pub(crate) instance_count: u32,
    /// `StartVertexLocation` / `BaseVertexLocation` for an indexed draw.
    pub(crate) vertex_start: u32,
    /// Indices to draw, for an indexed draw.
    pub(crate) index_count: u32,
    /// Whether the draw reads the index buffer.
    pub(crate) indexed: bool,
}

/// One recorded GPU command.
///
/// Every variant carries the state it consumed, so replay needs nothing but the
/// command list and the resources it names. Copies, `UpdateSubresource` and
/// `Map`/`Unmap` are *not* commands: they write the resource's CPU mirror
/// ([`ResourceRecord::bytes`]), which is the source of truth the GPU copy is
/// uploaded from, so they need no GPU command of their own.
#[derive(Debug, Clone)]
pub(crate) enum Command {
    /// `ClearRenderTargetView`.
    ClearRenderTarget {
        /// The view object.
        view: u64,
        /// The colour, in D3D's own `RGBA` order.
        color: [f32; 4],
    },
    /// `ClearDepthStencilView`.
    ClearDepthStencil {
        /// The view object.
        view: u64,
        /// The depth to write, when `D3D11_CLEAR_DEPTH` was set.
        depth: Option<f32>,
        /// The stencil value to write, when `D3D11_CLEAR_STENCIL` was set.
        stencil: Option<u8>,
    },
    /// `Draw`, `DrawIndexed`, and their instanced forms.
    Draw {
        /// The state the draw consumed.
        bindings: Box<Bindings>,
        /// What to draw.
        args: DrawArgs,
    },
    /// `DrawInstancedIndirect` / `DrawIndexedInstancedIndirect`.
    DrawIndirect {
        /// The state the draw consumed.
        bindings: Box<Bindings>,
        /// The argument buffer.
        buffer: u64,
        /// Byte offset of the arguments.
        offset: u64,
        /// Whether the arguments are indexed-draw ones.
        indexed: bool,
    },
    /// `Dispatch`.
    Dispatch {
        /// The state the dispatch consumed.
        bindings: Box<Bindings>,
        /// Threadgroup counts.
        groups: (u32, u32, u32),
    },
    /// `DispatchIndirect`.
    DispatchIndirect {
        /// The state the dispatch consumed.
        bindings: Box<Bindings>,
        /// The argument buffer.
        buffer: u64,
        /// Byte offset of the arguments.
        offset: u64,
    },
    /// `GenerateMips`.
    GenerateMips {
        /// The shader resource view to build the chain for.
        view: u64,
    },
    /// `ResolveSubresource`.
    ///
    /// The CPU mirror is already resolved when this is recorded; the command is
    /// what makes Metal resolve the *GPU* copy, which is the one a draw of a
    /// multisampled target wrote.
    ResolveSubresource {
        /// The single-sample destination resource.
        dest: u64,
        /// The destination subresource.
        dest_subresource: u32,
        /// The multisampled source resource.
        source: u64,
        /// The source subresource.
        source_subresource: u32,
    },
}

/// Host-side state for `d3d11.dll`.
///
/// One slot in [`crate::state::DllStateMap`], created by the first guest call
/// that needs it, so a guest that never touches D3D11 allocates nothing.
#[derive(Debug)]
pub struct D3d11State {
    refs: HashMap<u64, u32>,
    resources: HashMap<u64, ResourceRecord>,
    views: HashMap<u64, ViewRecord>,
    input_layouts: HashMap<u64, Vec<InputElement>>,
    shaders: HashMap<u64, ShaderRecord>,
    states: HashMap<u64, StateDesc>,
    queries: HashMap<u64, QueryRecord>,
    devices: HashMap<u64, DeviceRecord>,
    /// Which device owns each object, for `ID3D11DeviceChild::GetDevice`.
    owners: HashMap<u64, u64>,
    contexts: HashMap<u64, ContextRecord>,
    command_lists: HashMap<u64, Vec<Command>>,
    /// The GPU replay, created by the first command that reaches Metal.
    renderer: Option<Renderer>,
}

impl Default for D3d11State {
    fn default() -> Self {
        Self::new()
    }
}

impl D3d11State {
    /// An empty table set: no devices, no resources, no GPU replay yet.
    pub(crate) fn new() -> Self {
        Self {
            refs: HashMap::default(),
            resources: HashMap::default(),
            views: HashMap::default(),
            input_layouts: HashMap::default(),
            shaders: HashMap::default(),
            states: HashMap::default(),
            queries: HashMap::default(),
            devices: HashMap::default(),
            owners: HashMap::default(),
            contexts: HashMap::default(),
            command_lists: HashMap::default(),
            renderer: None,
        }
    }

    // ── reference counting ─────────────────────────────────────────────

    /// Record a freshly allocated object: one reference.
    pub(crate) fn insert(&mut self, object: u64) {
        self.refs.insert(object, 1);
    }

    /// `AddRef`: the new reference count.
    pub(crate) fn add_ref(&mut self, object: u64) -> u32 {
        let refcount = self.refs.entry(object).or_insert(1);
        *refcount = refcount.saturating_add(1);
        *refcount
    }

    /// `Release`: the remaining count, dropping the object's record at zero.
    ///
    /// A released object takes its record with it, so no later call can read a
    /// resource the guest no longer holds. The GPU-side copy is *not* dropped
    /// here: the replay owns it and reclaims a cache entry the next time it
    /// looks up an object that no longer resolves.
    pub(crate) fn release(&mut self, object: u64) -> u32 {
        let Some(refcount) = self.refs.get_mut(&object) else {
            return 0;
        };
        *refcount = refcount.saturating_sub(1);
        let remaining = *refcount;
        if remaining == 0 {
            self.refs.remove(&object);
            self.resources.remove(&object);
            self.views.remove(&object);
            self.input_layouts.remove(&object);
            self.shaders.remove(&object);
            self.states.remove(&object);
            self.queries.remove(&object);
            self.devices.remove(&object);
            self.owners.remove(&object);
            self.contexts.remove(&object);
            self.command_lists.remove(&object);
        }
        remaining
    }

    /// Whether `object` is one this table handed out and the guest still holds.
    pub(crate) fn is_live(&self, object: u64) -> bool {
        self.refs.contains_key(&object)
    }

    // ── resources ──────────────────────────────────────────────────────

    /// One resource.
    pub(crate) fn resource(&self, object: u64) -> Option<&ResourceRecord> {
        self.resources.get(&object)
    }

    /// One resource, mutably.
    pub(crate) fn resource_mut(&mut self, object: u64) -> Option<&mut ResourceRecord> {
        self.resources.get_mut(&object)
    }

    /// Record a new resource object.
    pub(crate) fn insert_resource(&mut self, object: u64, record: ResourceRecord) {
        self.refs.insert(object, 1);
        self.resources.insert(object, record);
    }

    // ── views ──────────────────────────────────────────────────────────

    /// One view.
    pub(crate) fn view(&self, object: u64) -> Option<&ViewRecord> {
        self.views.get(&object)
    }

    /// Record a new view object.
    pub(crate) fn insert_view(&mut self, object: u64, record: ViewRecord) {
        self.refs.insert(object, 1);
        self.views.insert(object, record);
    }

    // ── input layouts ──────────────────────────────────────────────────

    /// One input layout's elements.
    pub(crate) fn input_layout(&self, object: u64) -> Option<&[InputElement]> {
        self.input_layouts.get(&object).map(Vec::as_slice)
    }

    /// Record a new input-layout object.
    pub(crate) fn insert_input_layout(&mut self, object: u64, elements: Vec<InputElement>) {
        self.refs.insert(object, 1);
        self.input_layouts.insert(object, elements);
    }

    // ── shaders ────────────────────────────────────────────────────────

    /// One shader object.
    pub(crate) fn shader(&self, object: u64) -> Option<&ShaderRecord> {
        self.shaders.get(&object)
    }

    /// Record a new shader object.
    pub(crate) fn insert_shader(&mut self, object: u64, record: ShaderRecord) {
        self.refs.insert(object, 1);
        self.shaders.insert(object, record);
    }

    // ── pipeline states ────────────────────────────────────────────────

    /// One blend/depth/rasterizer/sampler state.
    pub(crate) fn state(&self, object: u64) -> Option<&StateDesc> {
        self.states.get(&object)
    }

    /// Record a new state object.
    pub(crate) fn insert_state(&mut self, object: u64, record: StateDesc) {
        self.refs.insert(object, 1);
        self.states.insert(object, record);
    }

    // ── queries ────────────────────────────────────────────────────────

    /// One query object.
    pub(crate) fn query(&self, object: u64) -> Option<&QueryRecord> {
        self.queries.get(&object)
    }

    /// One query object, mutably.
    pub(crate) fn query_mut(&mut self, object: u64) -> Option<&mut QueryRecord> {
        self.queries.get_mut(&object)
    }

    /// Record a new query object.
    pub(crate) fn insert_query(&mut self, object: u64, record: QueryRecord) {
        self.refs.insert(object, 1);
        self.queries.insert(object, record);
    }

    // ── devices and contexts ───────────────────────────────────────────

    /// One device.
    pub(crate) fn device(&self, object: u64) -> Option<&DeviceRecord> {
        self.devices.get(&object)
    }

    /// Record a new device object.
    pub(crate) fn insert_device(&mut self, object: u64, record: DeviceRecord) {
        self.refs.insert(object, 1);
        self.devices.insert(object, record);
    }

    /// One context.
    pub(crate) fn context(&self, object: u64) -> Option<&ContextRecord> {
        self.contexts.get(&object)
    }

    /// One context, mutably.
    pub(crate) fn context_mut(&mut self, object: u64) -> Option<&mut ContextRecord> {
        self.contexts.get_mut(&object)
    }

    /// Record a new context object.
    pub(crate) fn insert_context(&mut self, object: u64, record: ContextRecord) {
        self.refs.insert(object, 1);
        self.contexts.insert(object, record);
    }

    /// Record which device owns `object`, for `ID3D11DeviceChild::GetDevice`.
    ///
    /// A device holds one per process in practice, but the mapping is kept per
    /// object rather than global so a second device (a deferred-context test, a
    /// layered device) cannot silently answer with the first one.
    pub(crate) fn alias_device(&mut self, object: u64, device: u64) {
        self.owners.insert(object, device);
    }

    /// The device owning `object`, or `0` when it was never registered.
    pub(crate) fn device_of(&self, object: u64) -> u64 {
        self.owners.get(&object).copied().unwrap_or(0)
    }

    // ── command lists ──────────────────────────────────────────────────

    /// The commands a finished command list holds.
    pub(crate) fn command_list(&self, object: u64) -> Option<&Vec<Command>> {
        self.command_lists.get(&object)
    }

    /// Record a new command list object.
    pub(crate) fn insert_command_list(&mut self, object: u64, commands: Vec<Command>) {
        self.refs.insert(object, 1);
        self.command_lists.insert(object, commands);
    }

    // ── GPU replay ─────────────────────────────────────────────────────

    /// Take the GPU replay out of the table for a submission.
    ///
    /// The replay needs `&mut` access to its own caches and `&` access to the
    /// records above, which cannot both be borrows of one `self`; lifting it
    /// out for the duration of [`D3d11State::with_renderer`] is what keeps the
    /// two apart without a second lock.
    pub(crate) fn take_renderer(&mut self) -> Option<Renderer> {
        self.renderer.take()
    }

    /// Put the GPU replay back after a submission.
    pub(crate) fn restore_renderer(&mut self, renderer: Renderer) {
        self.renderer = Some(renderer);
    }
}

/// The bound state and recorded commands of one `ID3D11DeviceContext`.
#[derive(Debug)]
pub(crate) struct ContextRecord {
    /// Whether this is a deferred context.
    pub(crate) deferred: bool,
    /// What the guest has bound.
    pub(crate) bindings: Bindings,
    /// Commands recorded but not yet submitted (`FinishCommandList`).
    pub(crate) recorded: Vec<Command>,
}

impl ContextRecord {
    /// A fresh context.
    pub(crate) fn new(deferred: bool) -> Self {
        Self {
            deferred,
            bindings: Bindings::default(),
            recorded: Vec::new(),
        }
    }
}
