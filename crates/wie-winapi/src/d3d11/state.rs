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
use safe_metal::blit::TextureRegion;

use crate::gpu::RenderTarget;

use super::formats::{block_edge, texel_bytes};
use super::render::Renderer;

/// `D3D11_SIMULTANEOUS_RENDER_TARGET_COUNT`.
pub(crate) const MAX_RENDER_TARGETS: usize = 8;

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

/// The guest block one `Map` handed out, until its `Unmap`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct MappedRange {
    /// The mapped subresource.
    pub(crate) subresource: u32,
    /// Guest VA of the block.
    pub(crate) guest: u64,
    /// Byte length of the block.
    pub(crate) len: usize,
    /// Whether the guest may have written it, so `Unmap` copies it back.
    pub(crate) write: bool,
    /// The block outlives the map ([`super::dynamic`]); whether it was a discard.
    pub(crate) kept: Option<bool>,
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
    /// `D3D11_RESOURCE_MISC_*` flags, which only `GetDesc` reports back.
    pub(crate) misc: u32,
    /// The CPU mirror: tightly packed mip rows, slice after slice.
    ///
    /// Empty while [`Self::gpu_newer`] holds, and for a swap chain backbuffer.
    pub(crate) bytes: Vec<u8>,
    /// The GPU copy holds texels the mirror does not: something drew, dispatched
    /// or blitted into it. The mirror is rebuilt by a readback before the CPU
    /// may look at it again.
    pub(crate) gpu_newer: bool,
    /// Bumped by every CPU write, so the GPU copy is re-uploaded exactly once.
    pub(crate) version: u64,
    /// The version whose write replaced the contents instead of adding to them:
    /// until it moves, the GPU copy may be written beside what draws still read.
    pub(crate) generation: u64,
    /// The block a dynamic buffer's maps share.
    pub(crate) block: super::dynamic::DynamicBlock,
    /// The swap chain backing this texture, when it is a backbuffer.
    pub(crate) swap_chain: Option<SwapChainBacking>,
    /// The maps currently handed out, one per subresource.
    pub(crate) mapped: Vec<MappedRange>,
}

impl ResourceRecord {
    /// A resource of `kind` with one texel, no flags and no contents: what each
    /// factory fills in from its own description.
    pub(crate) fn new(kind: ResourceKind) -> Self {
        Self {
            kind,
            format: super::FORMAT_UNKNOWN,
            bind: 0,
            usage: super::USAGE_DEFAULT,
            cpu_access: 0,
            width: 1,
            height: 1,
            depth: 1,
            mip_levels: 1,
            array_size: 1,
            sample_count: 1,
            byte_stride: 0,
            misc: 0,
            bytes: Vec::new(),
            gpu_newer: false,
            version: 1,
            generation: 1,
            block: super::dynamic::DynamicBlock::default(),
            swap_chain: None,
            mapped: Vec::new(),
        }
    }

    /// Bytes per texel of `format` (per 4x4 block of a compressed one), or
    /// `None` for a format WIE does not size.
    pub(crate) fn bytes_per_pixel(format: u32) -> Option<u32> {
        texel_bytes(format)
    }

    /// `(mip, slice)` of subresource `sub`, or `None` past the last one.
    pub(crate) fn subresource(&self, sub: u32) -> Option<(u32, u32)> {
        let mips = self.mip_levels.max(1);
        let (mip, slice) = (sub % mips, sub / mips);
        (slice < self.array_size.max(1)).then_some((mip, slice))
    }

    /// Extent in texels of mip `mip`.
    pub(crate) fn mip_extent(&self, mip: u32) -> [u32; 3] {
        let shift = mip.min(31);
        let height = match self.kind {
            ResourceKind::Buffer | ResourceKind::Texture1D => 1,
            _ => (self.height >> shift).max(1),
        };
        let depth = if self.kind == ResourceKind::Texture3D {
            (self.depth >> shift).max(1)
        } else {
            1
        };
        [(self.width >> shift).max(1), height, depth]
    }

    /// Bytes one row of `width` texels takes; a row of a compressed format is a
    /// row of blocks.
    pub(crate) fn row_bytes(&self, width: u32) -> u32 {
        if self.kind == ResourceKind::Buffer {
            return width;
        }
        width
            .div_ceil(block_edge(self.format))
            .saturating_mul(Self::bytes_per_pixel(self.format).unwrap_or(4))
            .saturating_mul(self.samples())
    }

    /// Rows `height` texels take: one per texel row, or one per block row.
    pub(crate) fn rows(&self, height: u32) -> u32 {
        height.div_ceil(block_edge(self.format))
    }

    /// The region of `sub` the box `[left, top, front, right, bottom, back]`
    /// names, clamped to the subresource; `None` for a bad subresource or an
    /// empty box. A buffer's box is its `left..right` byte range alone.
    pub(crate) fn region(&self, sub: u32, bounds: Option<[u32; 6]>) -> Option<TextureRegion> {
        let (mip, slice) = self.subresource(sub)?;
        let extent = self.mip_extent(mip);
        let (origin, size) = match bounds {
            None => ([0; 3], extent),
            Some([left, _, _, right, _, _]) if self.kind == ResourceKind::Buffer => (
                [left, 0, 0],
                [right.min(extent[0]).checked_sub(left)?, 1, 1],
            ),
            Some([left, top, front, right, bottom, back]) => (
                [left, top, front],
                [
                    right.min(extent[0]).checked_sub(left)?,
                    bottom.min(extent[1]).checked_sub(top)?,
                    back.min(extent[2]).checked_sub(front)?,
                ],
            ),
        };
        (!size.contains(&0)).then_some(TextureRegion {
            slice,
            mip,
            origin,
            size,
        })
    }

    /// Bytes per row and per depth plane of `region`, packed tightly.
    pub(crate) fn region_pitches(&self, region: &TextureRegion) -> (u32, u32) {
        let row = self.row_bytes(region.size[0]);
        (row, row.saturating_mul(self.rows(region.size[1])))
    }

    /// Byte length of `region`, packed tightly.
    pub(crate) fn region_len(&self, region: &TextureRegion) -> usize {
        let plane = usize::try_from(self.region_pitches(region).1).unwrap_or(0);
        plane.saturating_mul(usize::try_from(region.size[2]).unwrap_or(0))
    }

    /// `(mirror offset, packed offset, length)` of every row of `region`.
    fn region_rows(&self, region: &TextureRegion) -> Option<Vec<(usize, usize, usize)>> {
        let sub = region
            .slice
            .checked_mul(self.mip_levels.max(1))?
            .checked_add(region.mip)?;
        let (start, _) = self.subresource_range(sub)?;
        let pitch = u64::from(self.row_pitch(region.mip));
        let plane = pitch.saturating_mul(u64::from(self.row_count(region.mip)));
        let [x, y, z] = region.origin;
        let (row, _) = self.region_pitches(region);
        let mut rows = Vec::new();
        let mut packed = 0_usize;
        let len = usize::try_from(row).ok()?;
        for depth in 0..region.size[2] {
            for line in 0..self.rows(region.size[1]) {
                let offset = u64::from(z.checked_add(depth)?)
                    .checked_mul(plane)?
                    .checked_add(u64::from(self.rows(y).checked_add(line)?).checked_mul(pitch)?)?
                    .checked_add(u64::from(self.row_bytes(x)))?;
                rows.push((
                    start.checked_add(usize::try_from(offset).ok()?)?,
                    packed,
                    len,
                ));
                packed = packed.checked_add(len)?;
            }
        }
        Some(rows)
    }

    /// `region`'s texels out of the mirror, packed tightly.
    pub(crate) fn read_region(&self, region: &TextureRegion) -> Option<Vec<u8>> {
        let mut out = vec![0_u8; self.region_len(region)];
        for (mirror, packed, len) in self.region_rows(region)? {
            let source = self.bytes.get(mirror..mirror.checked_add(len)?)?;
            out.get_mut(packed..packed.checked_add(len)?)?
                .copy_from_slice(source);
        }
        Some(out)
    }

    /// Write tightly packed `texels` over `region` of the mirror.
    pub(crate) fn write_region(&mut self, region: &TextureRegion, texels: &[u8]) -> Option<()> {
        self.ensure_mirror();
        for (mirror, packed, len) in self.region_rows(region)? {
            let source = texels.get(packed..packed.checked_add(len)?)?;
            self.bytes
                .get_mut(mirror..mirror.checked_add(len)?)?
                .copy_from_slice(source);
        }
        self.touch();
        Some(())
    }

    /// Give an empty mirror its storage back, zero-filled.
    pub(crate) fn ensure_mirror(&mut self) {
        if self.bytes.is_empty() {
            self.bytes = vec![0; self.total_bytes()];
        }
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
        self.row_bytes(self.mip_extent(mip)[0])
    }

    /// Rows in mip `mip`.
    pub(crate) fn row_count(&self, mip: u32) -> u32 {
        self.rows(self.mip_extent(mip)[1])
    }

    /// Byte offset and length of subresource `sub` inside [`Self::bytes`].
    ///
    /// `sub = mip + slice * mip_levels`, D3D11's own numbering, so a slice's
    /// whole mip chain is contiguous.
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

    /// Bump the version after a CPU write, so the GPU copy is refreshed.
    pub(crate) fn touch(&mut self) {
        self.version = self.version.wrapping_add(1);
        self.generation = self.version;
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
    /// Mips the view spans, already clamped to the resource.
    pub(crate) mip_count: u32,
    /// The first array slice (or 3D depth plane) the view names.
    pub(crate) slice: u32,
    /// Slices the view spans, already clamped to the resource.
    pub(crate) slice_count: u32,
    /// The shape a shader sees through the view.
    pub(crate) shape: ViewShape,
}

/// The shape of a view, in the terms Metal's texture types split on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ViewShape {
    Buffer,
    D1,
    D1Array,
    D2,
    D2Array,
    D2Multisample,
    D3,
    Cube,
    CubeArray,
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
    pub(crate) program: Option<std::sync::Arc<crate::gpu::shader::TranslatedShader>>,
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

/// One render target's half of a blend state, in the guest's own terms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct TargetBlend {
    /// `BlendEnable`.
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

impl Default for TargetBlend {
    /// D3D11's default: no blending, every channel written.
    fn default() -> Self {
        Self {
            enable: false,
            src_blend: 2,
            dst_blend: 1,
            blend_op: 1,
            src_blend_alpha: 2,
            dst_blend_alpha: 1,
            blend_op_alpha: 1,
            write_mask: 0xF,
        }
    }
}

/// A blend state's parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub(crate) struct BlendDesc {
    /// `AlphaToCoverageEnable`.
    pub(crate) alpha_to_coverage: bool,
    /// One entry per render target; without `IndependentBlendEnable` they are
    /// all copies of the first.
    pub(crate) targets: [TargetBlend; MAX_RENDER_TARGETS],
}

impl BlendDesc {
    /// Whether the first target blends with the pixel shader's second output,
    /// which only a one-target draw may.
    pub(crate) fn is_dual_source(&self) -> bool {
        self.targets.first().is_some_and(|target| {
            let factors = [
                target.src_blend,
                target.dst_blend,
                target.src_blend_alpha,
                target.dst_blend_alpha,
            ];
            // `D3D11_BLEND_SRC1_COLOR` to `D3D11_BLEND_INV_SRC1_ALPHA`.
            target.enable && factors.iter().any(|factor| (16..=19).contains(factor))
        })
    }
}

/// One face's stencil test and updates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct StencilFace {
    /// `StencilFailOp`.
    pub(crate) fail: u32,
    /// `StencilDepthFailOp`.
    pub(crate) depth_fail: u32,
    /// `StencilPassOp`.
    pub(crate) pass: u32,
    /// `StencilFunc`.
    pub(crate) compare: u32,
}

impl Default for StencilFace {
    /// Keep on every outcome, compare always.
    fn default() -> Self {
        Self {
            fail: 1,
            depth_fail: 1,
            pass: 1,
            compare: 8,
        }
    }
}

/// A depth-stencil state's parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct DepthStencilDesc {
    /// `DepthEnable`.
    pub(crate) depth_enable: bool,
    /// `DepthWriteMask` (`1` = all).
    pub(crate) depth_write: bool,
    /// `DepthFunc`.
    pub(crate) depth_func: u32,
    /// `StencilEnable`.
    pub(crate) stencil_enable: bool,
    /// `StencilReadMask` and `StencilWriteMask`.
    pub(crate) stencil_masks: (u8, u8),
    /// `FrontFace`.
    pub(crate) front: StencilFace,
    /// `BackFace`.
    pub(crate) back: StencilFace,
}

impl Default for DepthStencilDesc {
    /// D3D11's default: a `LESS` depth test that writes, no stencil.
    fn default() -> Self {
        Self {
            depth_enable: true,
            depth_write: true,
            depth_func: 2,
            stencil_enable: false,
            stencil_masks: (0xFF, 0xFF),
            front: StencilFace::default(),
            back: StencilFace::default(),
        }
    }
}

/// A rasterizer state's parameters.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct RasterizerDesc {
    /// `FillMode` (`2` = wireframe, `3` = solid).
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
    /// `BorderColor`.
    pub(crate) border_color: [f32; 4],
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
        self.border_color.map(f32::to_bits).hash(state);
    }
}

impl SamplerDesc {
    /// D3D11's default sampler: linear filtering, clamp, no comparison.
    pub(crate) const fn new() -> Self {
        Self {
            filter: 0x15,
            address_u: 3,
            address_v: 3,
            address_w: 3,
            comparison: 1,
            min_lod: 0.0,
            max_lod: f32::MAX,
            max_anisotropy: 1,
            border_color: [1.0; 4],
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
    /// Byte offset into each constant buffer, from `*SetConstantBuffers1`'s
    /// `pFirstConstant`; parallel to `constant_buffers`, 0 when absent.
    pub(crate) constant_offsets: Vec<u32>,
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
    /// Byte offset into each constant buffer, from `*SetConstantBuffers1`'s
    /// `pFirstConstant`; parallel to `constant_buffers`, 0 when absent.
    pub(crate) constant_offsets: [Vec<u32>; STAGES],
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
    /// `OMSetDepthStencilState`'s `StencilRef`.
    pub(crate) stencil_ref: u32,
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
            constant_offsets: std::array::from_fn(|_| Vec::new()),
            shader_resources: std::array::from_fn(|_| Vec::new()),
            samplers: std::array::from_fn(|_| Vec::new()),
            unordered_access: Vec::new(),
            viewports: Vec::new(),
            scissor: None,
            blend_state: None,
            blend_factor: [1.0; 4],
            depth_stencil_state: None,
            stencil_ref: 0,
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
    /// `StartIndexLocation` for an indexed draw.
    pub(crate) start_index: u32,
    /// `StartInstanceLocation`.
    pub(crate) first_instance: u32,
    /// Indices to draw, for an indexed draw.
    pub(crate) index_count: u32,
    /// Whether the draw reads the index buffer.
    pub(crate) indexed: bool,
}

/// One recorded GPU command.
///
/// Every variant carries the state it consumed, so replay needs nothing but the
/// command list and the resources it names. A CPU write or a copy is a command
/// only once its destination lives on the GPU; until then it lands in the
/// resource's mirror ([`ResourceRecord::bytes`]), which the first use uploads.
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
    /// A CPU write into a texture that already lives on the GPU.
    Upload {
        /// The destination texture.
        dest: u64,
        /// Where the texels go.
        region: TextureRegion,
        /// The texels, `pitches` apart.
        bytes: Vec<u8>,
        /// Bytes per row and per depth plane of `bytes`.
        pitches: (u32, u32),
    },
    /// `CopySubresourceRegion` between two textures.
    CopyTexture {
        /// The destination texture.
        dest: u64,
        /// Destination `(slice, mip, origin)`.
        target: (u32, u32, [u32; 3]),
        /// The source texture.
        source: u64,
        /// The source box.
        region: TextureRegion,
    },
    /// `ResolveSubresource` of a texture the GPU rendered.
    ResolveSubresource {
        /// The single-sample destination resource.
        dest: u64,
        /// The destination subresource.
        dest_subresource: u32,
        /// The multisampled source resource.
        source: u64,
        /// The source subresource.
        source_subresource: u32,
        /// The `DXGI_FORMAT` both are interpreted as.
        format: u32,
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
    /// Released objects the GPU caches have not dropped yet. The replay drains
    /// this before each submission, so an address the guest heap reuses never
    /// finds the previous object's GPU copy.
    retired: Vec<u64>,
    /// The guest blocks of released dynamic buffers, for `Release` to free.
    loose_blocks: Vec<u64>,
    /// References the runtime itself holds on a resource, one per view of it.
    internal_refs: HashMap<u64, u32>,
    /// The description a view or state object was created from, which its
    /// `GetDesc` hands back.
    descriptions: HashMap<u64, Vec<u8>>,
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
            retired: Vec::new(),
            loose_blocks: Vec::new(),
            internal_refs: HashMap::default(),
            descriptions: HashMap::default(),
            renderer: None,
        }
    }

    // ── reference counting ─────────────────────────────────────────────

    /// Record a freshly allocated object: one reference.
    pub(crate) fn insert(&mut self, object: u64) {
        self.register(object);
    }

    /// Give a new object its first reference.
    fn register(&mut self, object: u64) {
        self.refs.insert(object, 1);
    }

    /// The objects released since the last call.
    pub(crate) fn take_retired(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.retired)
    }

    /// The guest blocks no resource uses any more.
    pub(crate) fn take_loose_blocks(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.loose_blocks)
    }

    /// Whether `object` has a texture on the GPU, whose contents are then
    /// changed by commands rather than through the mirror.
    pub(crate) fn is_resident(&self, object: u64) -> bool {
        self.renderer
            .as_ref()
            .is_some_and(|renderer| renderer.holds_texture(object))
    }

    /// Remember the bytes an object was described with.
    pub(crate) fn describe(&mut self, object: u64, description: Vec<u8>) {
        self.descriptions.insert(object, description);
    }

    /// The bytes an object was described with.
    pub(crate) fn description(&self, object: u64) -> Option<&[u8]> {
        self.descriptions.get(&object).map(Vec::as_slice)
    }

    /// `AddRef`: the new reference count.
    pub(crate) fn add_ref(&mut self, object: u64) -> u32 {
        let refcount = self.refs.entry(object).or_insert(1);
        *refcount = refcount.saturating_add(1);
        *refcount
    }

    /// Take a guest reference on `object` if it is a device of this module.
    pub(crate) fn add_device_ref(&mut self, object: u64) {
        if self.devices.contains_key(&object) {
            self.add_ref(object);
        }
    }

    /// `Release`: the remaining count, dropping the object's record at zero.
    ///
    /// A resource a view still names outlives its last guest reference, as it
    /// does in D3D11: a guest routinely releases a texture once it has the view.
    /// The GPU-side copy is dropped by the replay, from [`Self::take_retired`].
    pub(crate) fn release(&mut self, object: u64) -> u32 {
        let Some(refcount) = self.refs.get_mut(&object) else {
            return 0;
        };
        *refcount = refcount.saturating_sub(1);
        let remaining = *refcount;
        if remaining == 0 && self.internal_refs.get(&object).copied().unwrap_or(0) == 0 {
            self.forget(object);
        }
        remaining
    }

    /// Drop every record of `object`, and the reference a view held.
    fn forget(&mut self, object: u64) {
        self.refs.remove(&object);
        let block = self
            .resources
            .remove(&object)
            .map_or(0, |record| record.block.guest);
        if block != 0 {
            self.loose_blocks.push(block);
        }
        let view = self.views.remove(&object);
        self.input_layouts.remove(&object);
        self.shaders.remove(&object);
        self.states.remove(&object);
        self.queries.remove(&object);
        self.devices.remove(&object);
        self.owners.remove(&object);
        self.contexts.remove(&object);
        self.command_lists.remove(&object);
        self.descriptions.remove(&object);
        self.retired.push(object);
        let Some(resource) = view.map(|view| view.resource) else {
            return;
        };
        let Some(held) = self.internal_refs.get_mut(&resource) else {
            return;
        };
        *held = held.saturating_sub(1);
        if *held == 0 {
            self.internal_refs.remove(&resource);
            if self.refs.get(&resource).copied().unwrap_or(0) == 0 {
                self.forget(resource);
            }
        }
    }

    /// Whether `object` is one this table handed out and the guest still holds.
    #[cfg(test)]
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
        self.register(object);
        self.resources.insert(object, record);
    }

    // ── views ──────────────────────────────────────────────────────────

    /// One view.
    pub(crate) fn view(&self, object: u64) -> Option<&ViewRecord> {
        self.views.get(&object)
    }

    /// Record a new view object.
    pub(crate) fn insert_view(&mut self, object: u64, record: ViewRecord) {
        self.register(object);
        let held = self.internal_refs.entry(record.resource).or_insert(0);
        *held = held.saturating_add(1);
        self.views.insert(object, record);
    }

    // ── input layouts ──────────────────────────────────────────────────

    /// One input layout's elements.
    pub(crate) fn input_layout(&self, object: u64) -> Option<&[InputElement]> {
        self.input_layouts.get(&object).map(Vec::as_slice)
    }

    /// Record a new input-layout object.
    pub(crate) fn insert_input_layout(&mut self, object: u64, elements: Vec<InputElement>) {
        self.register(object);
        self.input_layouts.insert(object, elements);
    }

    // ── shaders ────────────────────────────────────────────────────────

    /// One shader object.
    pub(crate) fn shader(&self, object: u64) -> Option<&ShaderRecord> {
        self.shaders.get(&object)
    }

    /// Record a new shader object.
    pub(crate) fn insert_shader(&mut self, object: u64, record: ShaderRecord) {
        self.register(object);
        self.shaders.insert(object, record);
    }

    // ── pipeline states ────────────────────────────────────────────────

    /// One blend/depth/rasterizer/sampler state.
    pub(crate) fn state(&self, object: u64) -> Option<&StateDesc> {
        self.states.get(&object)
    }

    /// Record a new state object.
    pub(crate) fn insert_state(&mut self, object: u64, record: StateDesc) {
        self.register(object);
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
        self.register(object);
        self.queries.insert(object, record);
    }

    // ── devices and contexts ───────────────────────────────────────────

    /// One device.
    pub(crate) fn device(&self, object: u64) -> Option<&DeviceRecord> {
        self.devices.get(&object)
    }

    /// Record a new device object.
    pub(crate) fn insert_device(&mut self, object: u64, record: DeviceRecord) {
        self.register(object);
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
        self.register(object);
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
        self.register(object);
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
