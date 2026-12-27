//! Render passes and the render command encoder.
//!
//! A pass is described by a [`RenderPassDescriptor`] (up to eight colour
//! attachments, an optional depth attachment and an optional stencil
//! attachment). [`begin`] validates that description — attachment sizes, mip
//! levels, formats, sample counts, `RENDER_TARGET` usage — and only then asks
//! Metal for an encoder.
//!
//! The returned [`RenderEncoder`] holds the command buffer's encoder claim for
//! as long as it lives (see `CommandBuffer::begin_encoder`), so no second
//! encoder can be opened and the buffer cannot be committed while
//! the pass is recording; dropping it ends the encoding. Every draw is checked
//! against the bound pipeline's vertex fetches and the buffers bound at those
//! slots before it is issued, because Metal answers a bad draw by reading
//! outside a resource or aborting the process rather than by returning an error.
//!
//! # No borrows of bound objects
//!
//! Nothing here borrows a pipeline, a buffer or a depth/stencil state for the
//! encoder's lifetime. A renderer that creates pipelines lazily — `if !cache.
//! contains_key(&key) { cache.insert(key, make_pipeline()?); }` in the middle of
//! a pass — mutates that cache while the encoder is alive, and a borrow would
//! forbid it. What the encoder keeps instead is:
//!
//! * an `Arc` clone of the bound pipeline's `PipelineInfo`, which is what draw
//!   validation reads;
//! * the address and byte length of each bound buffer, which is all the
//!   redundant-binding check and the fetch bounds check need.
//!
//! Dropping the Rust wrapper after binding is safe because the command buffer
//! retains every resource an encoder binds: `MTLCommandBuffer`'s
//! `retainedReferences` property defaults to `true`, and this crate never sets
//! it to `false`. The crate relies on that default; see
//! [`RenderEncoder::set_vertex_buffer`] and
//! [`RenderEncoder::set_vertex_texture`] for the two places that depend on it.

use std::ffi::c_void;
use std::fmt;
use std::ptr::NonNull;
use std::sync::Arc;

use bytemuck::Pod;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::{
    MTLBuffer, MTLClearColor, MTLCommandBuffer, MTLCommandEncoder, MTLCullMode, MTLDepthClipMode,
    MTLDrawIndexedPrimitivesIndirectArguments, MTLDrawPrimitivesIndirectArguments, MTLIndexType,
    MTLLoadAction, MTLPrimitiveType, MTLRenderCommandEncoder, MTLRenderPassDescriptor,
    MTLRenderStages, MTLResource, MTLScissorRect, MTLStorageMode, MTLStoreAction,
    MTLTriangleFillMode, MTLViewport, MTLWinding,
};

use crate::buffer::Buffer;
use crate::command::{CommandBuffer, EncoderGuard};
use crate::depth_stencil::DepthStencilState;
use crate::error::{Error, Result, check_range};
use crate::pipeline::{PipelineInfo, RenderPipelineState, VertexFetch};
use crate::query::VISIBILITY_SLOT_LEN;
use crate::sampler::SamplerState;
use crate::sync::Fence;
use crate::texture::{MAX_TEXTURE_DIMENSION_2D, PixelFormat, Texture, TextureUsage};

/// Colour attachments Metal allows in one render pass.
const MAX_COLOR_ATTACHMENTS: usize = 8;
/// Buffer arguments Metal guarantees per shader stage.
const MAX_BUFFER_SLOTS: u32 = 31;
/// Texture arguments per shader stage of the Apple6 GPU family and later, which
/// is every Apple Silicon Mac.
pub const MAX_TEXTURE_SLOTS: u32 = 128;
/// Sampler arguments Metal guarantees per shader stage.
const MAX_SAMPLER_SLOTS: u32 = 16;
/// Largest payload `setVertexBytes`/`setFragmentBytes` accepts.
const MAX_INLINE_BYTES: usize = 4096;
/// Bytes one indirect draw reads from its argument buffer.
const INDIRECT_PRIMITIVES_ARGS_LEN: u64 = size_of::<MTLDrawPrimitivesIndirectArguments>() as u64;
/// Bytes one indirect indexed draw reads from its argument buffer.
const INDIRECT_INDEXED_ARGS_LEN: u64 =
    size_of::<MTLDrawIndexedPrimitivesIndirectArguments>() as u64;
/// Alignment Metal requires of an indirect draw's buffer offset.
const INDIRECT_ARGS_ALIGNMENT: u64 = 4;
/// Every stage a render pass runs, which is what a whole-pass fence covers.
///
/// objc2-metal exposes only the per-stage `updateFence:afterStages:` and
/// `waitForFence:beforeStages:` on a render encoder, so the plain
/// `updateFence:` a D3D barrier expects is expressed by naming all stages.
pub(crate) const ALL_RENDER_STAGES: MTLRenderStages = MTLRenderStages::Vertex
    .union(MTLRenderStages::Fragment)
    .union(MTLRenderStages::Tile);

/// The primitive a draw assembles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PrimitiveType {
    Point,
    Line,
    LineStrip,
    Triangle,
    TriangleStrip,
}

impl PrimitiveType {
    fn to_mtl(self) -> MTLPrimitiveType {
        match self {
            Self::Point => MTLPrimitiveType::Point,
            Self::Line => MTLPrimitiveType::Line,
            Self::LineStrip => MTLPrimitiveType::LineStrip,
            Self::Triangle => MTLPrimitiveType::Triangle,
            Self::TriangleStrip => MTLPrimitiveType::TriangleStrip,
        }
    }
}

/// The width of one index in an index buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IndexType {
    /// 16-bit indices.
    U16,
    /// 32-bit indices.
    U32,
}

impl IndexType {
    /// Size of one index in bytes.
    pub fn size(self) -> u64 {
        match self {
            Self::U16 => 2,
            Self::U32 => 4,
        }
    }

    fn to_mtl(self) -> MTLIndexType {
        match self {
            Self::U16 => MTLIndexType::UInt16,
            Self::U32 => MTLIndexType::UInt32,
        }
    }
}

/// Which triangle faces are discarded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CullMode {
    None,
    Front,
    Back,
}

impl CullMode {
    fn to_mtl(self) -> MTLCullMode {
        match self {
            Self::None => MTLCullMode::None,
            Self::Front => MTLCullMode::Front,
            Self::Back => MTLCullMode::Back,
        }
    }
}

impl Default for CullMode {
    /// Metal's initial state: nothing is culled.
    fn default() -> Self {
        Self::None
    }
}

/// Which winding counts as the front face.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Winding {
    Clockwise,
    CounterClockwise,
}

impl Winding {
    fn to_mtl(self) -> MTLWinding {
        match self {
            Self::Clockwise => MTLWinding::Clockwise,
            Self::CounterClockwise => MTLWinding::CounterClockwise,
        }
    }
}

impl Default for Winding {
    /// Metal's initial state.
    fn default() -> Self {
        Self::Clockwise
    }
}

/// How triangles are rasterized.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FillMode {
    Fill,
    Lines,
}

impl FillMode {
    fn to_mtl(self) -> MTLTriangleFillMode {
        match self {
            Self::Fill => MTLTriangleFillMode::Fill,
            Self::Lines => MTLTriangleFillMode::Lines,
        }
    }
}

impl Default for FillMode {
    /// Metal's initial state.
    fn default() -> Self {
        Self::Fill
    }
}

/// What a colour attachment holds when the pass begins.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ColorLoad {
    /// Keep what the texture already holds.
    Load,
    /// Fill the attachment with a constant.
    Clear {
        red: f32,
        green: f32,
        blue: f32,
        alpha: f32,
    },
    /// Leave the previous contents undefined; the pass overwrites it.
    DontCare,
}

impl ColorLoad {
    fn to_mtl(self) -> (MTLLoadAction, MTLClearColor) {
        match self {
            Self::Load => (MTLLoadAction::Load, transparent_black()),
            Self::Clear {
                red,
                green,
                blue,
                alpha,
            } => (
                MTLLoadAction::Clear,
                MTLClearColor {
                    red: f64::from(red),
                    green: f64::from(green),
                    blue: f64::from(blue),
                    alpha: f64::from(alpha),
                },
            ),
            Self::DontCare => (MTLLoadAction::DontCare, transparent_black()),
        }
    }
}

/// What a depth attachment holds when the pass begins.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DepthLoad {
    /// Keep what the texture already holds.
    Load,
    /// Fill the depth buffer with a constant, normally `1.0`.
    Clear(f32),
    /// Leave the previous contents undefined.
    DontCare,
}

impl DepthLoad {
    fn to_mtl(self) -> (MTLLoadAction, f64) {
        match self {
            Self::Load => (MTLLoadAction::Load, 0.0),
            Self::Clear(depth) => (MTLLoadAction::Clear, f64::from(depth)),
            Self::DontCare => (MTLLoadAction::DontCare, 0.0),
        }
    }
}

/// What a stencil attachment holds when the pass begins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StencilLoad {
    /// Keep what the texture already holds.
    Load,
    /// Fill the stencil buffer with a constant.
    Clear(u32),
    /// Leave the previous contents undefined.
    DontCare,
}

impl StencilLoad {
    fn to_mtl(self) -> (MTLLoadAction, u32) {
        match self {
            Self::Load => (MTLLoadAction::Load, 0),
            Self::Clear(value) => (MTLLoadAction::Clear, value),
            Self::DontCare => (MTLLoadAction::DontCare, 0),
        }
    }
}

/// What happens to an attachment when the pass ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StoreAction {
    /// Write the contents back to the texture.
    Store,
    /// Discard them.
    DontCare,
    /// Resolve the multisampled attachment into its
    /// [`ColorAttachment::with_resolve_texture`] and discard the samples.
    MultisampleResolve,
    /// Resolve into the resolve texture *and* keep the samples.
    StoreAndMultisampleResolve,
}

impl StoreAction {
    fn to_mtl(self) -> MTLStoreAction {
        match self {
            Self::Store => MTLStoreAction::Store,
            Self::DontCare => MTLStoreAction::DontCare,
            Self::MultisampleResolve => MTLStoreAction::MultisampleResolve,
            Self::StoreAndMultisampleResolve => MTLStoreAction::StoreAndMultisampleResolve,
        }
    }

    /// Whether this action is the resolve half of `MultisampleResolve`.
    fn is_resolve(self) -> bool {
        matches!(
            self,
            Self::MultisampleResolve | Self::StoreAndMultisampleResolve
        )
    }
}

/// One colour attachment of a render pass.
#[derive(Clone, Copy)]
pub struct ColorAttachment<'a> {
    texture: &'a Texture,
    mip_level: u32,
    depth_plane: u32,
    load: ColorLoad,
    store: StoreAction,
    resolve_texture: Option<&'a Texture>,
}

impl<'a> ColorAttachment<'a> {
    /// Attach `texture`, keeping its contents before and after the pass.
    pub fn new(texture: &'a Texture) -> Self {
        Self {
            texture,
            mip_level: 0,
            depth_plane: 0,
            load: ColorLoad::Load,
            store: StoreAction::Store,
            resolve_texture: None,
        }
    }

    /// Resolve the multisampled `texture` into `resolve` when the pass ends.
    ///
    /// `resolve` must be single-sample, the same size and format as this
    /// attachment, and created with [`TextureUsage::RENDER_TARGET`]; its mip
    /// level 0 receives the result. The store action is raised to
    /// [`StoreAction::StoreAndMultisampleResolve`] so that the samples survive
    /// as well, which is what a `D3D11_RESOLVE`-then-read sequence needs; choose
    /// [`StoreAction::MultisampleResolve`] with [`Self::with_store`] to drop
    /// them instead.
    pub fn with_resolve_texture(mut self, resolve: &'a Texture) -> Self {
        self.resolve_texture = Some(resolve);
        if !self.store.is_resolve() {
            self.store = StoreAction::StoreAndMultisampleResolve;
        }
        self
    }

    /// Render into `mip_level` instead of the base level.
    pub fn with_mip_level(mut self, mip_level: u32) -> Self {
        self.mip_level = mip_level;
        self
    }

    /// Render into this plane of a 3D texture instead of the first.
    pub fn with_depth_plane(mut self, depth_plane: u32) -> Self {
        self.depth_plane = depth_plane;
        self
    }

    /// Choose what the attachment holds when the pass begins.
    pub fn with_load(mut self, load: ColorLoad) -> Self {
        self.load = load;
        self
    }

    /// Choose whether the result is written back.
    pub fn with_store(mut self, store: StoreAction) -> Self {
        self.store = store;
        self
    }
}

/// The depth attachment of a render pass.
#[derive(Clone, Copy)]
pub struct DepthAttachment<'a> {
    texture: &'a Texture,
    load: DepthLoad,
    store: StoreAction,
}

impl<'a> DepthAttachment<'a> {
    /// Attach `texture`, keeping its contents before and after the pass.
    pub fn new(texture: &'a Texture) -> Self {
        Self {
            texture,
            load: DepthLoad::Load,
            store: StoreAction::Store,
        }
    }

    /// Choose what the attachment holds when the pass begins.
    pub fn with_load(mut self, load: DepthLoad) -> Self {
        self.load = load;
        self
    }

    /// Choose whether the result is written back.
    pub fn with_store(mut self, store: StoreAction) -> Self {
        self.store = store;
        self
    }
}

/// The stencil attachment of a render pass.
#[derive(Clone, Copy)]
pub struct StencilAttachment<'a> {
    texture: &'a Texture,
    load: StencilLoad,
    store: StoreAction,
}

impl<'a> StencilAttachment<'a> {
    /// Attach `texture`, keeping its contents before and after the pass.
    pub fn new(texture: &'a Texture) -> Self {
        Self {
            texture,
            load: StencilLoad::Load,
            store: StoreAction::Store,
        }
    }

    /// Choose what the attachment holds when the pass begins.
    pub fn with_load(mut self, load: StencilLoad) -> Self {
        self.load = load;
        self
    }

    /// Choose whether the result is written back.
    pub fn with_store(mut self, store: StoreAction) -> Self {
        self.store = store;
        self
    }
}

/// Everything a render pass writes to.
#[derive(Clone, Default)]
pub struct RenderPassDescriptor<'a> {
    colors: Vec<ColorAttachment<'a>>,
    depth: Option<DepthAttachment<'a>>,
    stencil: Option<StencilAttachment<'a>>,
    /// Where occlusion-query results land. Set through
    /// [`crate::query::RenderPassDescriptor::visibility_result_buffer`], so the
    /// mode and the buffer are described in one place.
    pub(crate) visibility: Option<&'a Buffer>,
    /// The size when there is no attachment.
    size: (u32, u32),
    samples: u32,
}

impl fmt::Debug for RenderPassDescriptor<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RenderPassDescriptor")
            .field("colors", &self.colors.len())
            .field("has_depth", &self.depth.is_some())
            .field("has_stencil", &self.stencil.is_some())
            .field("has_visibility", &self.visibility.is_some())
            .finish()
    }
}

impl<'a> RenderPassDescriptor<'a> {
    /// An empty pass. Add at least one attachment before [`begin`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Append a colour attachment.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when the pass already has Metal's eight
    /// colour attachments.
    pub fn push_color(&mut self, attachment: ColorAttachment<'a>) -> Result<()> {
        if self.colors.len() >= MAX_COLOR_ATTACHMENTS {
            return Err(Error::InvalidArgument(
                "a render pass has at most eight colour attachments",
            ));
        }
        self.colors.push(attachment);
        Ok(())
    }

    /// The size of a pass that has no attachments, and only runs shaders that
    /// write somewhere else, and how many samples a pixel of it has. Attachments
    /// say both for the others.
    pub fn set_size_without_attachments(&mut self, width: u32, height: u32, samples: u32) {
        self.size = (width, height);
        self.samples = samples;
    }

    /// Set, or replace, the depth attachment.
    pub fn set_depth(&mut self, attachment: DepthAttachment<'a>) {
        self.depth = Some(attachment);
    }

    /// Set, or replace, the stencil attachment.
    pub fn set_stencil(&mut self, attachment: StencilAttachment<'a>) {
        self.stencil = Some(attachment);
    }
}

/// The one size, sample count and set of formats every attachment of a pass
/// shares, and every pipeline drawn in it must match.
#[derive(Clone, Copy)]
struct PassTarget {
    width: u32,
    height: u32,
    sample_count: u32,
    color_formats: [Option<PixelFormat>; MAX_COLOR_ATTACHMENTS],
    depth_format: Option<PixelFormat>,
    stencil_format: Option<PixelFormat>,
    /// Byte length of the pass's visibility result buffer, when it has one.
    visibility_capacity: Option<u64>,
}

impl PassTarget {
    fn empty() -> Self {
        Self {
            width: 0,
            height: 0,
            sample_count: 0,
            color_formats: [None; MAX_COLOR_ATTACHMENTS],
            depth_format: None,
            stencil_format: None,
            visibility_capacity: None,
        }
    }

    /// Fold one attachment's extent into the pass extent.
    fn fit(&mut self, width: u32, height: u32, sample_count: u32) -> Result<()> {
        if self.width == 0 {
            self.width = width;
            self.height = height;
            self.sample_count = sample_count;
            return Ok(());
        }
        if self.width != width || self.height != height {
            return Err(Error::InvalidArgument(
                "render pass attachments differ in size",
            ));
        }
        if self.sample_count != sample_count {
            return Err(Error::InvalidArgument(
                "render pass attachments differ in sample count",
            ));
        }
        Ok(())
    }
}

/// Pixel size and sample count of `texture` at `level`.
///
/// The sample count comes from the texture's cached metadata, not from a live
/// `sampleCount` call: a pass is described entirely by numbers the crate already
/// checks.
fn extent(texture: &Texture, level: u32) -> Result<(u32, u32, u32)> {
    if level >= texture.mip_levels.max(1) {
        return Err(Error::InvalidArgument(
            "attachment mip level is out of range",
        ));
    }
    let width = texture.width.checked_shr(level).unwrap_or(0).max(1);
    let height = texture.height.checked_shr(level).unwrap_or(0).max(1);
    if texture.width == 0 || texture.height == 0 {
        return Err(Error::InvalidArgument("attachment texture has zero extent"));
    }
    if texture.sample_count == 0 {
        return Err(Error::InvalidArgument("attachment texture has no samples"));
    }
    Ok((width, height, texture.sample_count))
}

impl RenderPassDescriptor<'_> {
    /// Check one colour attachment's MSAA resolve target against the attachment
    /// it resolves.
    fn validate_resolve(
        &self,
        attachment: &ColorAttachment<'_>,
        width: u32,
        height: u32,
        samples: u32,
    ) -> Result<()> {
        let Some(resolve) = attachment.resolve_texture else {
            if attachment.store.is_resolve() {
                return Err(Error::InvalidArgument(
                    "a resolve store action needs a resolve texture",
                ));
            }
            return Ok(());
        };
        if samples <= 1 {
            return Err(Error::InvalidArgument(
                "a resolve target needs a multisampled colour attachment",
            ));
        }
        if !attachment.store.is_resolve() {
            return Err(Error::InvalidArgument(
                "a resolve texture needs a resolve store action",
            ));
        }
        if resolve.sample_count() != 1 {
            return Err(Error::InvalidArgument(
                "a resolve texture must be single-sample",
            ));
        }
        if !resolve.usage().contains(TextureUsage::RENDER_TARGET) {
            return Err(Error::InvalidArgument(
                "resolve texture was not created with RENDER_TARGET usage",
            ));
        }
        if resolve.format != attachment.texture.format {
            return Err(Error::InvalidArgument(
                "resolve texture format differs from its colour attachment",
            ));
        }
        let (resolve_width, resolve_height, _) = extent(resolve, 0)?;
        if resolve_width != width || resolve_height != height {
            return Err(Error::InvalidArgument(
                "resolve texture differs in size from its colour attachment",
            ));
        }
        Ok(())
    }

    /// Check the description and fold it into the target every draw must match.
    fn validate(&self) -> Result<PassTarget> {
        let empty = self.colors.is_empty() && self.depth.is_none() && self.stencil.is_none();
        let fits = |side: u32| (1..=MAX_TEXTURE_DIMENSION_2D).contains(&side);
        if empty && !(fits(self.size.0) && fits(self.size.1) && matches!(self.samples, 1 | 2 | 4)) {
            return Err(Error::InvalidArgument(
                "a render pass needs at least one attachment, or a size",
            ));
        }
        if self.colors.len() > MAX_COLOR_ATTACHMENTS {
            return Err(Error::InvalidArgument(
                "a render pass has at most eight colour attachments",
            ));
        }
        let mut target = PassTarget::empty();
        if empty {
            target.fit(self.size.0, self.size.1, self.samples)?;
        }
        for (index, attachment) in self.colors.iter().enumerate() {
            if attachment.texture.format.is_depth() || attachment.texture.format.has_stencil() {
                return Err(Error::InvalidArgument(
                    "colour attachment uses a depth or stencil format",
                ));
            }
            if !attachment
                .texture
                .usage()
                .contains(TextureUsage::RENDER_TARGET)
            {
                return Err(Error::InvalidArgument(
                    "colour attachment texture was not created with RENDER_TARGET usage",
                ));
            }
            let (width, height, samples) = extent(attachment.texture, attachment.mip_level)?;
            let depth = attachment.texture.depth.checked_shr(attachment.mip_level);
            if attachment.depth_plane >= depth.unwrap_or(0).max(1) {
                return Err(Error::InvalidArgument(
                    "attachment depth plane is out of range",
                ));
            }
            self.validate_resolve(attachment, width, height, samples)?;
            target.fit(width, height, samples)?;
            if let Some(slot) = target.color_formats.get_mut(index) {
                *slot = Some(attachment.texture.format);
            }
        }
        if let Some(depth) = &self.depth {
            if !depth.texture.format.is_depth() {
                return Err(Error::InvalidArgument(
                    "depth attachment does not use a depth format",
                ));
            }
            if !depth.texture.usage().contains(TextureUsage::RENDER_TARGET) {
                return Err(Error::InvalidArgument(
                    "depth attachment texture was not created with RENDER_TARGET usage",
                ));
            }
            if depth.texture.format.has_stencil() && self.stencil.is_none() {
                return Err(Error::InvalidArgument(
                    "a depth+stencil attachment also needs a stencil attachment",
                ));
            }
            let (width, height, samples) = extent(depth.texture, 0)?;
            target.fit(width, height, samples)?;
            target.depth_format = Some(depth.texture.format);
        }
        if let Some(stencil) = &self.stencil {
            if !stencil.texture.format.has_stencil() {
                return Err(Error::InvalidArgument(
                    "stencil attachment has no stencil aspect",
                ));
            }
            if !stencil
                .texture
                .usage()
                .contains(TextureUsage::RENDER_TARGET)
            {
                return Err(Error::InvalidArgument(
                    "stencil attachment texture was not created with RENDER_TARGET usage",
                ));
            }
            if let Some(depth) = &self.depth
                && depth.texture.format != stencil.texture.format
            {
                return Err(Error::InvalidArgument(
                    "depth and stencil attachments use different formats",
                ));
            }
            let (width, height, samples) = extent(stencil.texture, 0)?;
            target.fit(width, height, samples)?;
            target.stencil_format = Some(stencil.texture.format);
        }
        if let Some(visibility) = self.visibility {
            if visibility.len < VISIBILITY_SLOT_LEN {
                return Err(Error::InvalidArgument(
                    "a visibility result buffer needs room for one 64-bit counter",
                ));
            }
            target.visibility_capacity = Some(visibility.len);
        }
        Ok(target)
    }
}

fn transparent_black() -> MTLClearColor {
    MTLClearColor {
        red: 0.0,
        green: 0.0,
        blue: 0.0,
        alpha: 0.0,
    }
}

/// Build Metal's pass descriptor from a checked description.
#[expect(unsafe_code, reason = "colour attachments are reached by subscript")]
fn build_metal_descriptor(
    pass: &RenderPassDescriptor<'_>,
) -> Result<Retained<MTLRenderPassDescriptor>> {
    let descriptor = MTLRenderPassDescriptor::renderPassDescriptor();
    if pass.colors.is_empty() && pass.depth.is_none() && pass.stencil.is_none() {
        descriptor.setRenderTargetWidth(nsu(pass.size.0));
        descriptor.setRenderTargetHeight(nsu(pass.size.1));
        descriptor.setDefaultRasterSampleCount(nsu(pass.samples));
    }
    let colors = descriptor.colorAttachments();
    for (index, attachment) in pass.colors.iter().enumerate() {
        // SAFETY: `push_color` never lets `index` reach eight, and a render pass
        // descriptor always carries eight colour-attachment entries.
        let slot = unsafe { colors.objectAtIndexedSubscript(index) };
        let (action, color) = attachment.load.to_mtl();
        slot.setTexture(Some(attachment.texture.raw()));
        slot.setLevel(nsu(attachment.mip_level));
        slot.setDepthPlane(nsu(attachment.depth_plane));
        slot.setLoadAction(action);
        slot.setStoreAction(attachment.store.to_mtl());
        slot.setClearColor(color);
        if let Some(resolve) = attachment.resolve_texture {
            slot.setResolveTexture(Some(resolve.raw()));
        }
    }
    if let Some(depth) = &pass.depth {
        let slot = descriptor.depthAttachment();
        let (action, clear) = depth.load.to_mtl();
        slot.setTexture(Some(depth.texture.raw()));
        slot.setLoadAction(action);
        slot.setStoreAction(depth.store.to_mtl());
        slot.setClearDepth(clear);
    }
    descriptor.setVisibilityResultBuffer(pass.visibility.map(Buffer::raw));
    if let Some(stencil) = &pass.stencil {
        let slot = descriptor.stencilAttachment();
        let (action, clear) = stencil.load.to_mtl();
        slot.setTexture(Some(stencil.texture.raw()));
        slot.setLoadAction(action);
        slot.setStoreAction(stencil.store.to_mtl());
        slot.setClearStencil(clear);
    }
    Ok(descriptor)
}

/// Start a render pass on `command_buffer`.
///
/// The returned encoder holds the command buffer's encoder claim for as long as
/// it lives: no second encoder, and no `commit` (which consumes the buffer while
/// it is borrowed).
///
/// # Errors
///
/// [`Error::InvalidArgument`] when the description is inconsistent (no
/// attachments, mismatched sizes or mip levels, a colour attachment with a
/// depth format, an attachment without `RENDER_TARGET` usage, a depth attachment
/// without one, a stencil attachment without a stencil aspect, another encoder
/// already open), and [`Error::Creation`] when Metal refuses the encoder.
pub fn begin<'a>(
    command_buffer: &'a CommandBuffer,
    descriptor: &RenderPassDescriptor<'_>,
) -> Result<RenderEncoder<'a>> {
    let target = descriptor.validate()?;
    let metal = build_metal_descriptor(descriptor)?;
    // The guard is held by the encoder, so the claim lasts exactly as long as
    // the encoder does and is released after `endEncoding`.
    let guard = command_buffer.begin_encoder()?;
    let raw = guard
        .raw()
        .renderCommandEncoderWithDescriptor(&metal)
        .ok_or(Error::Creation("render command encoder"))?;
    Ok(RenderEncoder {
        raw: Some(raw),
        _guard: guard,
        state: State {
            target,
            pipeline: None,
            depth_stencil: None,
            vertex: [Slot::default(); MAX_BUFFER_SLOTS as usize],
            fragment: [Slot::default(); MAX_BUFFER_SLOTS as usize],
            cull: CullMode::default(),
            winding: Winding::default(),
            fill: FillMode::default(),
            viewport: MTLViewport {
                originX: 0.0,
                originY: 0.0,
                width: f64::from(target.width),
                height: f64::from(target.height),
                znear: 0.0,
                zfar: 1.0,
            },
            scissor: MTLScissorRect {
                x: 0,
                y: 0,
                width: nsu(target.width),
                height: nsu(target.height),
            },
            depth_bias: (0.0, 0.0, 0.0),
            stencil_reference: (0, 0),
            stats: EncoderStats::default(),
        },
    })
}

/// How much a pass did, and how much redundant state it avoided.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EncoderStats {
    /// Draw calls issued to Metal.
    pub draws: u32,
    /// Render-pipeline bindings that reached Metal.
    pub pipeline_switches: u32,
    /// State calls and bindings skipped because the encoder already held them.
    pub redundant_skipped: u32,
}

/// What is bound at one buffer argument slot, tracked by identity and extent
/// rather than by a borrow.
///
/// The address is the bound `MTLBuffer`'s, kept only for the redundant-binding
/// check; nothing dereferences it. The command buffer retains the buffer itself
/// (`retainedReferences` defaults to `true`), so the wrapper may be dropped while
/// the pass is recording.
#[derive(Clone, Copy, Default)]
struct Slot {
    /// Address of the bound buffer, `None` when the slot is empty or holds
    /// inline bytes.
    buffer: Option<*const ()>,
    /// Byte length of that buffer when it was bound.
    len: u64,
    /// Byte offset the slot was bound with.
    offset: u64,
    /// Set when the slot holds inline bytes, whose extent is the copy's length.
    inline_len: Option<u64>,
}

impl Slot {
    /// Offset and length a fetch through this slot may read.
    fn extent(&self) -> Option<(u64, u64)> {
        match self.buffer {
            Some(_) => Some((self.offset, self.len)),
            None => self.inline_len.map(|len| (0, len)),
        }
    }
}

/// The address of an `MTLBuffer`, used as binding identity.
fn buffer_address(buffer: &Buffer) -> *const () {
    std::ptr::from_ref(buffer.raw()).cast::<()>()
}

/// The address of an `MTLDepthStencilState`, used as binding identity.
fn depth_stencil_address(state: &DepthStencilState) -> *const () {
    std::ptr::from_ref(state.raw()).cast::<()>()
}

/// Every bit of encoder state worth tracking, kept apart from `raw` so the
/// encoder borrow and the state borrow are disjoint.
///
/// No field borrows a pipeline, a buffer or a depth/stencil state: the pipeline's
/// metadata is an `Arc` clone and bindings are addresses, so the caller stays
/// free to mutate whatever cache those objects came from.
struct State {
    target: PassTarget,
    /// The bound pipeline's validation metadata, cloned from its `Arc`.
    pipeline: Option<Arc<PipelineInfo>>,
    /// Address of the bound depth/stencil state.
    depth_stencil: Option<*const ()>,
    vertex: [Slot; MAX_BUFFER_SLOTS as usize],
    fragment: [Slot; MAX_BUFFER_SLOTS as usize],
    cull: CullMode,
    winding: Winding,
    fill: FillMode,
    viewport: MTLViewport,
    scissor: MTLScissorRect,
    depth_bias: (f32, f32, f32),
    stencil_reference: (u32, u32),
    stats: EncoderStats,
}

/// Records one render pass.
///
/// Ending is automatic: [`RenderEncoder::end`] consumes the encoder, and
/// dropping it ends the encoding too. Nothing here is `Send` or `Sync`, which
/// matches Apple's rule that an encoder belongs to the thread recording it.
pub struct RenderEncoder<'a> {
    raw: Option<Retained<ProtocolObject<dyn MTLRenderCommandEncoder>>>,
    /// The command buffer's encoder claim. Declared after `raw` so it drops
    /// after `endEncoding` has run.
    _guard: EncoderGuard<'a>,
    state: State,
}

impl RenderEncoder<'_> {
    /// End the pass and report what it did.
    pub fn end(mut self) -> EncoderStats {
        self.finish();
        self.state.stats
    }

    /// What the pass has done so far.
    pub fn stats(&self) -> EncoderStats {
        self.state.stats
    }

    /// Byte length of the pass's visibility result buffer, when it has one.
    pub(crate) fn visibility_capacity(&self) -> Option<u64> {
        self.state.target.visibility_capacity
    }

    fn finish(&mut self) {
        if let Some(raw) = self.raw.take() {
            raw.endEncoding();
        }
    }

    /// The underlying Metal object, or an error once the pass has ended.
    ///
    /// Sibling modules (`argument`, `query`) record on the same encoder through
    /// this, so that the ended check happens in one place.
    pub(crate) fn raw_encoder(&self) -> Result<&ProtocolObject<dyn MTLRenderCommandEncoder>> {
        self.raw
            .as_deref()
            .ok_or(Error::InvalidArgument("render encoder already ended"))
    }

    fn parts(&mut self) -> Result<(&ProtocolObject<dyn MTLRenderCommandEncoder>, &mut State)> {
        match self.raw.as_ref() {
            Some(raw) => Ok((raw, &mut self.state)),
            None => Err(Error::InvalidArgument("render encoder already ended")),
        }
    }

    /// Bind a render pipeline whose formats and sample count match this pass.
    ///
    /// The pipeline need not outlive the pass: its validation metadata is a
    /// cheap `Arc` clone and Metal's command buffer retains the state object
    /// itself, so a pipeline created into a cache mid-pass can be bound and the
    /// cache mutated again afterwards.
    ///
    /// Re-binding the pipeline that is already bound is skipped, which is what
    /// [`EncoderStats::redundant_skipped`] counts.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when the pipeline's colour, depth or stencil
    /// formats or its sample count differ from the pass attachments. Metal
    /// aborts the process for that mismatch, so it is rejected here.
    pub fn set_pipeline(&mut self, pipeline: &RenderPipelineState) -> Result<()> {
        let (encoder, state) = self.parts()?;
        let info = pipeline.info();
        if state
            .pipeline
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, info))
        {
            bump(&mut state.stats.redundant_skipped);
            return Ok(());
        }
        validate_pipeline(&state.target, info)?;
        encoder.setRenderPipelineState(pipeline.raw());
        state.pipeline = Some(Arc::clone(info));
        bump(&mut state.stats.pipeline_switches);
        Ok(())
    }

    /// Bind `buffer` at vertex buffer slot `index`.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when `index` is not below Metal's 31 buffer
    /// slots, [`Error::OutOfBounds`] when `offset` is past the buffer's end.
    pub fn set_vertex_buffer(&mut self, index: u32, buffer: &Buffer, offset: u64) -> Result<()> {
        self.bind_buffer(Stage::Vertex, index, buffer, offset)
    }

    /// Bind `buffer` at fragment buffer slot `index`.
    ///
    /// # Errors
    ///
    /// As [`RenderEncoder::set_vertex_buffer`].
    pub fn set_fragment_buffer(&mut self, index: u32, buffer: &Buffer, offset: u64) -> Result<()> {
        self.bind_buffer(Stage::Fragment, index, buffer, offset)
    }

    #[expect(
        unsafe_code,
        reason = "setVertexBuffer/setFragmentBuffer take an unchecked offset"
    )]
    fn bind_buffer(
        &mut self,
        stage: Stage,
        index: u32,
        buffer: &Buffer,
        offset: u64,
    ) -> Result<()> {
        let (encoder, state) = self.parts()?;
        let slot_index = argument_index(index, MAX_BUFFER_SLOTS, "buffer argument index")?;
        if offset > buffer.len {
            return Err(Error::OutOfBounds {
                what: "buffer binding offset",
                start: offset,
                len: 0,
                limit: buffer.len,
            });
        }
        let address = buffer_address(buffer);
        let slots = stage.slots_mut(state);
        let slot = slots
            .get_mut(slot_index)
            .ok_or(Error::InvalidArgument("buffer argument index out of range"))?;
        if slot.inline_len.is_none() && slot.offset == offset && slot.buffer == Some(address) {
            bump(&mut state.stats.redundant_skipped);
            return Ok(());
        }
        // SAFETY: `slot_index` is below Metal's 31 buffer slots and `offset` was
        // checked against the buffer length. Metal's command buffer retains
        // every bound resource (`retainedReferences` is true and never cleared),
        // so the binding outlives this borrow of `buffer`.
        unsafe {
            match stage {
                Stage::Vertex => encoder.setVertexBuffer_offset_atIndex(
                    Some(buffer.raw()),
                    nsu_u64(offset),
                    slot_index,
                ),
                Stage::Fragment => encoder.setFragmentBuffer_offset_atIndex(
                    Some(buffer.raw()),
                    nsu_u64(offset),
                    slot_index,
                ),
            }
        }
        slot.buffer = Some(address);
        slot.len = buffer.len;
        slot.offset = offset;
        slot.inline_len = None;
        Ok(())
    }

    /// Copy `data` into vertex buffer slot `index`.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when `index` is not below Metal's 31 buffer
    /// slots or the payload is empty or larger than Metal's 4 KB limit.
    pub fn set_vertex_bytes<T: Pod>(&mut self, index: u32, data: &[T]) -> Result<()> {
        self.set_bytes(Stage::Vertex, index, bytemuck::cast_slice(data))
    }

    /// Copy `data` into fragment buffer slot `index`.
    ///
    /// # Errors
    ///
    /// As [`RenderEncoder::set_vertex_bytes`].
    pub fn set_fragment_bytes<T: Pod>(&mut self, index: u32, data: &[T]) -> Result<()> {
        self.set_bytes(Stage::Fragment, index, bytemuck::cast_slice(data))
    }

    #[expect(
        unsafe_code,
        reason = "setVertexBytes/setFragmentBytes take a raw pointer"
    )]
    fn set_bytes(&mut self, stage: Stage, index: u32, bytes: &[u8]) -> Result<()> {
        if bytes.is_empty() {
            return Err(Error::InvalidArgument(
                "inline argument data must not be empty",
            ));
        }
        if bytes.len() > MAX_INLINE_BYTES {
            return Err(Error::InvalidArgument(
                "inline argument data exceeds Metal's 4 KB limit",
            ));
        }
        let (encoder, state) = self.parts()?;
        let slot_index = argument_index(index, MAX_BUFFER_SLOTS, "buffer argument index")?;
        // Metal wants a 4-byte-aligned pointer; `&[T]` only promises T's.
        let aligned;
        let data = if alignment_ok(bytes.as_ptr()) {
            bytes
        } else {
            aligned = aligned_copy(bytes);
            bytemuck::cast_slice::<u32, u8>(&aligned)
                .get(..bytes.len())
                .ok_or(Error::InvalidArgument("inline argument data is too long"))?
        };
        let pointer = NonNull::new(data.as_ptr().cast_mut().cast::<c_void>())
            .ok_or(Error::InvalidArgument("inline argument pointer is null"))?;
        // SAFETY: `pointer` addresses `data.len()` initialised bytes, which is at
        // most 4096 and 4-byte aligned; Metal copies the payload before returning.
        unsafe {
            match stage {
                Stage::Vertex => {
                    encoder.setVertexBytes_length_atIndex(pointer, data.len(), slot_index)
                }
                Stage::Fragment => {
                    encoder.setFragmentBytes_length_atIndex(pointer, data.len(), slot_index)
                }
            }
        }
        let slots = stage.slots_mut(state);
        if let Some(slot) = slots.get_mut(slot_index) {
            slot.buffer = None;
            slot.offset = 0;
            slot.inline_len = Some(u64::try_from(data.len()).unwrap_or(u64::MAX));
        }
        Ok(())
    }

    /// Bind `texture` at vertex texture slot `index`.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when `index` is not below
    /// [`MAX_TEXTURE_SLOTS`].
    pub fn set_vertex_texture(&mut self, index: u32, texture: &Texture) -> Result<()> {
        self.bind_texture(Stage::Vertex, index, texture)
    }

    /// Bind `texture` at fragment texture slot `index`.
    ///
    /// # Errors
    ///
    /// As [`RenderEncoder::set_vertex_texture`].
    pub fn set_fragment_texture(&mut self, index: u32, texture: &Texture) -> Result<()> {
        self.bind_texture(Stage::Fragment, index, texture)
    }

    #[expect(unsafe_code, reason = "setVertex/FragmentTexture take an index")]
    fn bind_texture(&mut self, stage: Stage, index: u32, texture: &Texture) -> Result<()> {
        let encoder = self.raw_encoder()?;
        let slot_index = argument_index(index, MAX_TEXTURE_SLOTS, "texture argument index")?;
        // SAFETY: `slot_index` is below `MAX_TEXTURE_SLOTS` and the caller
        // keeps `texture` alive while the command buffer may reference it.
        unsafe {
            match stage {
                Stage::Vertex => encoder.setVertexTexture_atIndex(Some(texture.raw()), slot_index),
                Stage::Fragment => {
                    encoder.setFragmentTexture_atIndex(Some(texture.raw()), slot_index)
                }
            }
        }
        Ok(())
    }

    /// Bind `sampler` at vertex sampler slot `index`.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when `index` is not below Metal's 16 sampler
    /// slots.
    pub fn set_vertex_sampler(&mut self, index: u32, sampler: &SamplerState) -> Result<()> {
        self.bind_sampler(Stage::Vertex, index, sampler)
    }

    /// Bind `sampler` at fragment sampler slot `index`.
    ///
    /// # Errors
    ///
    /// As [`RenderEncoder::set_vertex_sampler`].
    pub fn set_fragment_sampler(&mut self, index: u32, sampler: &SamplerState) -> Result<()> {
        self.bind_sampler(Stage::Fragment, index, sampler)
    }

    #[expect(unsafe_code, reason = "setVertex/FragmentSampler take an index")]
    fn bind_sampler(&mut self, stage: Stage, index: u32, sampler: &SamplerState) -> Result<()> {
        let encoder = self.raw_encoder()?;
        let slot_index = argument_index(index, MAX_SAMPLER_SLOTS, "sampler argument index")?;
        // SAFETY: `slot_index` is below Metal's 16 sampler slots, and sampler
        // state objects are immutable once created.
        unsafe {
            match stage {
                Stage::Vertex => {
                    encoder.setVertexSamplerState_atIndex(Some(sampler.raw()), slot_index)
                }
                Stage::Fragment => {
                    encoder.setFragmentSamplerState_atIndex(Some(sampler.raw()), slot_index)
                }
            }
        }
        Ok(())
    }

    /// Set the viewport, in pixels of the pass attachment.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when a value is not finite, the extent is empty,
    /// or the depth range leaves `0..=1`. A negative height flips the picture, and
    /// a near depth above the far one reverses it, as Metal and Vulkan both allow.
    pub fn set_viewport(
        &mut self,
        origin_x: f64,
        origin_y: f64,
        width: f64,
        height: f64,
        znear: f64,
        zfar: f64,
    ) -> Result<()> {
        if ![origin_x, origin_y, width, height, znear, zfar]
            .into_iter()
            .all(f64::is_finite)
        {
            return Err(Error::InvalidArgument("viewport values must be finite"));
        }
        if width <= 0.0 || height == 0.0 {
            return Err(Error::InvalidArgument("viewport must have a positive size"));
        }
        if !(0.0..=1.0).contains(&znear) || !(0.0..=1.0).contains(&zfar) {
            return Err(Error::InvalidArgument(
                "viewport depth range must lie in 0..=1",
            ));
        }
        let viewport = MTLViewport {
            originX: origin_x,
            originY: origin_y,
            width,
            height,
            znear,
            zfar,
        };
        let (encoder, state) = self.parts()?;
        if state.viewport == viewport {
            bump(&mut state.stats.redundant_skipped);
            return Ok(());
        }
        encoder.setViewport(viewport);
        state.viewport = viewport;
        Ok(())
    }

    /// Set the scissor rectangle, clamped to the pass attachment.
    ///
    /// Metal rejects a rectangle that reaches outside the attachment, so one
    /// that does is clamped here; a clamped-to-empty rectangle draws nothing.
    pub fn set_scissor(&mut self, x: u32, y: u32, width: u32, height: u32) -> Result<()> {
        let (encoder, state) = self.parts()?;
        let left = x.min(state.target.width);
        let top = y.min(state.target.height);
        let scissor = MTLScissorRect {
            x: nsu(left),
            y: nsu(top),
            width: nsu(width.min(state.target.width.saturating_sub(left))),
            height: nsu(height.min(state.target.height.saturating_sub(top))),
        };
        if state.scissor == scissor {
            bump(&mut state.stats.redundant_skipped);
            return Ok(());
        }
        encoder.setScissorRect(scissor);
        state.scissor = scissor;
        Ok(())
    }

    /// Set which faces are culled.
    pub fn set_cull_mode(&mut self, mode: CullMode) -> Result<()> {
        let (encoder, state) = self.parts()?;
        if state.cull == mode {
            bump(&mut state.stats.redundant_skipped);
            return Ok(());
        }
        encoder.setCullMode(mode.to_mtl());
        state.cull = mode;
        Ok(())
    }

    /// Set which winding counts as the front face.
    pub fn set_front_facing_winding(&mut self, winding: Winding) -> Result<()> {
        let (encoder, state) = self.parts()?;
        if state.winding == winding {
            bump(&mut state.stats.redundant_skipped);
            return Ok(());
        }
        encoder.setFrontFacingWinding(winding.to_mtl());
        state.winding = winding;
        Ok(())
    }

    /// Set how triangles are rasterized.
    pub fn set_triangle_fill_mode(&mut self, mode: FillMode) -> Result<()> {
        let (encoder, state) = self.parts()?;
        if state.fill == mode {
            bump(&mut state.stats.redundant_skipped);
            return Ok(());
        }
        encoder.setTriangleFillMode(mode.to_mtl());
        state.fill = mode;
        Ok(())
    }

    /// Clamp depths outside the viewport's range instead of clipping there.
    pub fn set_depth_clamp(&mut self, clamp: bool) -> Result<()> {
        let encoder = self.raw_encoder()?;
        encoder.setDepthClipMode(if clamp {
            MTLDepthClipMode::Clamp
        } else {
            MTLDepthClipMode::Clip
        });
        Ok(())
    }

    /// Bind a depth/stencil test state.
    ///
    /// Metal resets the depth bias and the stencil reference when this binds a
    /// different state, so the tracked values are reset to Metal's defaults
    /// here too. Binding the state that is already current is skipped
    /// entirely; that keeps the bias and reference values set since then, which
    /// is what callers mean by re-binding the same state.
    ///
    /// Without a depth or stencil attachment nothing is bound: every test
    /// passes, where Metal would test against a depth nobody wrote.
    pub fn set_depth_stencil_state(&mut self, state_ref: &DepthStencilState) -> Result<()> {
        let (encoder, state) = self.parts()?;
        if state.target.depth_format.is_none() && state.target.stencil_format.is_none() {
            return Ok(());
        }
        let address = depth_stencil_address(state_ref);
        if state.depth_stencil == Some(address) {
            bump(&mut state.stats.redundant_skipped);
            return Ok(());
        }
        encoder.setDepthStencilState(Some(state_ref.raw()));
        state.depth_stencil = Some(address);
        state.depth_bias = (0.0, 0.0, 0.0);
        state.stencil_reference = (0, 0);
        Ok(())
    }

    /// Set the stencil reference value of the front and back faces.
    pub fn set_stencil_reference(&mut self, front: u32, back: u32) -> Result<()> {
        let (encoder, state) = self.parts()?;
        if state.stencil_reference == (front, back) {
            bump(&mut state.stats.redundant_skipped);
            return Ok(());
        }
        encoder.setStencilFrontReferenceValue_backReferenceValue(front, back);
        state.stencil_reference = (front, back);
        Ok(())
    }

    /// Set the constant blend colour used by every attachment.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when a component is not finite.
    pub fn set_blend_color(&mut self, color: [f32; 4]) -> Result<()> {
        if !color.into_iter().all(f32::is_finite) {
            return Err(Error::InvalidArgument(
                "blend colour components must be finite",
            ));
        }
        let encoder = self.raw_encoder()?;
        encoder.setBlendColorRed_green_blue_alpha(color[0], color[1], color[2], color[3]);
        Ok(())
    }

    /// Set the depth bias applied to rasterized fragments.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when a value is not finite.
    pub fn set_depth_bias(&mut self, bias: f32, slope_scale: f32, clamp: f32) -> Result<()> {
        if ![bias, slope_scale, clamp].into_iter().all(f32::is_finite) {
            return Err(Error::InvalidArgument("depth bias values must be finite"));
        }
        let (encoder, state) = self.parts()?;
        if state.depth_bias == (bias, slope_scale, clamp) {
            bump(&mut state.stats.redundant_skipped);
            return Ok(());
        }
        encoder.setDepthBias_slopeScale_clamp(bias, slope_scale, clamp);
        state.depth_bias = (bias, slope_scale, clamp);
        Ok(())
    }

    /// Draw `vertex_count` vertices of `primitive`, once per instance.
    ///
    /// A zero vertex or instance count is a no-op: nothing is bound and nothing
    /// is issued.
    ///
    /// # Errors
    ///
    /// [`Error::MissingBinding`] when no pipeline is bound or a vertex buffer
    /// the pipeline fetches from is unbound, and [`Error::OutOfBounds`] when a
    /// fetched element would reach past the end of a bound buffer.
    #[expect(unsafe_code, reason = "drawPrimitives is an unsafe call")]
    pub fn draw_primitives(
        &mut self,
        primitive: PrimitiveType,
        vertex_start: u32,
        vertex_count: u32,
        instance_count: u32,
        base_instance: u32,
    ) -> Result<()> {
        if vertex_count == 0 || instance_count == 0 {
            return Ok(());
        }
        let (encoder, state) = self.parts()?;
        let pipeline = ready_pipeline(&state.pipeline)?;
        check_fetches(
            &pipeline.vertex_fetches,
            &state.vertex,
            u64::from(vertex_start),
            u64::from(vertex_count),
            u64::from(base_instance),
            u64::from(instance_count),
        )?;
        // SAFETY: the pipeline is bound, every fetch it reads fits in a buffer
        // bound at that slot, and all counts are plain integers.
        unsafe {
            encoder.drawPrimitives_vertexStart_vertexCount_instanceCount_baseInstance(
                primitive.to_mtl(),
                nsu(vertex_start),
                nsu(vertex_count),
                nsu(instance_count),
                nsu(base_instance),
            );
        }
        bump(&mut state.stats.draws);
        Ok(())
    }

    /// Draw with indices read from `index_buffer`.
    ///
    /// `vertex_range` is the smallest and largest vertex index in the index
    /// list, and it is what lets the vertex fetches be bounds-checked without
    /// reading the indices on the CPU. See [`IndexRange`] for the ways to
    /// obtain one: [`IndexRange::of_u16`] / [`IndexRange::of_u32`] from the
    /// list the caller builds, or a ring allocation that uploads the indices
    /// and returns their range together
    /// ([`RingBuffer::alloc_indices_u16`](crate::ring::RingBuffer::alloc_indices_u16),
    /// [`RingBuffer::alloc_indices_u32`](crate::ring::RingBuffer::alloc_indices_u32)).
    /// [`RenderEncoder::draw_indexed_primitives_scan`] computes it from the
    /// buffer instead, at the cost of an O(n) pass over it.
    ///
    /// The check is only as good as the range: indices written into
    /// `index_buffer` *after* the range was computed make it stale, and a
    /// stale range that understates the list is not caught here. Uploading and
    /// computing in one step through a ring allocation is what keeps the two
    /// from diverging; recompute the range whenever the buffer's contents
    /// change.
    ///
    /// A zero index or instance count is a no-op.
    ///
    /// # Errors
    ///
    /// [`Error::MissingBinding`] when no pipeline is bound or a fetched vertex
    /// buffer is unbound, [`Error::InvalidArgument`] when the index offset is
    /// not a multiple of the index size or the vertex range goes negative, and
    /// [`Error::OutOfBounds`] when the indices or a fetched element reach past
    /// the end of a buffer.
    #[expect(
        unsafe_code,
        clippy::too_many_arguments,
        reason = "drawIndexedPrimitives is an unsafe call and its parameters mirror it"
    )]
    pub fn draw_indexed_primitives(
        &mut self,
        primitive: PrimitiveType,
        index_count: u32,
        index_type: IndexType,
        index_buffer: &Buffer,
        index_offset: u64,
        vertex_range: IndexRange,
        instance_count: u32,
        base_vertex: i32,
        base_instance: u32,
    ) -> Result<()> {
        if index_count == 0 || instance_count == 0 {
            return Ok(());
        }
        let (encoder, state) = self.parts()?;
        let pipeline = ready_pipeline(&state.pipeline)?;
        check_index_buffer(index_count, index_type, index_buffer, index_offset)?;
        check_indexed_vertices(
            &pipeline.vertex_fetches,
            &state.vertex,
            vertex_range,
            base_vertex,
            u64::from(base_instance),
            u64::from(instance_count),
        )?;
        let base_vertex = isize::try_from(base_vertex)
            .map_err(|_| Error::InvalidArgument("base vertex does not fit Metal's index type"))?;
        // SAFETY: the pipeline is bound, the index range was checked against the
        // index buffer and the vertex fetches against the bound vertex buffers.
        unsafe {
            encoder.drawIndexedPrimitives_indexCount_indexType_indexBuffer_indexBufferOffset_instanceCount_baseVertex_baseInstance(
                primitive.to_mtl(),
                nsu(index_count),
                index_type.to_mtl(),
                index_buffer.raw(),
                nsu_u64(index_offset),
                nsu(instance_count),
                base_vertex,
                nsu(base_instance),
            );
        }
        bump(&mut state.stats.draws);
        Ok(())
    }

    /// Draw with indices read from `index_buffer`, computing the vertex range by
    /// scanning the buffer on the CPU.
    ///
    /// Slower than passing an [`IndexRange`] the caller already knows: this
    /// reads every index once before the draw, and needs a `Shared` index
    /// buffer. What the scan buys is a range that matches what is in the
    /// buffer at draw time, rather than one computed before the upload.
    ///
    /// # Errors
    ///
    /// As [`RenderEncoder::draw_indexed_primitives`], plus
    /// [`Error::InvalidArgument`] when the index buffer does not use shared
    /// storage.
    #[expect(
        clippy::too_many_arguments,
        reason = "the parameters mirror the Metal draw call"
    )]
    pub fn draw_indexed_primitives_scan(
        &mut self,
        primitive: PrimitiveType,
        index_count: u32,
        index_type: IndexType,
        index_buffer: &Buffer,
        index_offset: u64,
        instance_count: u32,
        base_vertex: i32,
        base_instance: u32,
    ) -> Result<()> {
        if index_count == 0 || instance_count == 0 {
            return Ok(());
        }
        check_index_buffer(index_count, index_type, index_buffer, index_offset)?;
        let strip = matches!(
            primitive,
            PrimitiveType::LineStrip | PrimitiveType::TriangleStrip
        );
        let vertex_range =
            scan_indices(index_count, index_type, index_buffer, index_offset, strip)?;
        self.draw_indexed_primitives(
            primitive,
            index_count,
            index_type,
            index_buffer,
            index_offset,
            vertex_range,
            instance_count,
            base_vertex,
            base_instance,
        )
    }

    /// Draw `vertex_count` vertices of `primitive`, once per instance, with a
    /// base instance.
    ///
    /// This is [`RenderEncoder::draw_primitives`] under the name the D3D
    /// `DrawInstanced` and `DrawInstancedIndirect` paths use, so the mapping
    /// from a D3D call to a Metal one needs no second validation path.
    ///
    /// # Errors
    ///
    /// As [`RenderEncoder::draw_primitives`].
    pub fn draw_primitives_instanced(
        &mut self,
        primitive: PrimitiveType,
        vertex_start: u32,
        vertex_count: u32,
        instance_count: u32,
        base_instance: u32,
    ) -> Result<()> {
        self.draw_primitives(
            primitive,
            vertex_start,
            vertex_count,
            instance_count,
            base_instance,
        )
    }

    /// Draw with indices, once per instance, with a base vertex and instance.
    ///
    /// This is [`RenderEncoder::draw_indexed_primitives`] under the D3D
    /// `DrawIndexedInstanced` name, so both spellings share one validation path.
    ///
    /// # Errors
    ///
    /// As [`RenderEncoder::draw_indexed_primitives`].
    #[expect(
        clippy::too_many_arguments,
        reason = "the parameters mirror the Metal draw call"
    )]
    pub fn draw_indexed_primitives_instanced(
        &mut self,
        primitive: PrimitiveType,
        index_count: u32,
        index_type: IndexType,
        index_buffer: &Buffer,
        index_offset: u64,
        vertex_range: IndexRange,
        instance_count: u32,
        base_vertex: i32,
        base_instance: u32,
    ) -> Result<()> {
        self.draw_indexed_primitives(
            primitive,
            index_count,
            index_type,
            index_buffer,
            index_offset,
            vertex_range,
            instance_count,
            base_vertex,
            base_instance,
        )
    }

    /// Draw with indices the CPU cannot scan, because the GPU writes them.
    ///
    /// As with an indirect draw, an index past the bound vertex buffers reaches
    /// past them on the GPU; only the index range itself is checked.
    ///
    /// # Errors
    ///
    /// [`Error::MissingBinding`] when no pipeline is bound, and
    /// [`Error::OutOfBounds`] when the indices reach past their buffer.
    #[expect(
        unsafe_code,
        clippy::too_many_arguments,
        reason = "drawIndexedPrimitives is an unsafe call and the parameters mirror it"
    )]
    pub fn draw_indexed_primitives_unscanned(
        &mut self,
        primitive: PrimitiveType,
        index_count: u32,
        index_type: IndexType,
        index_buffer: &Buffer,
        index_offset: u64,
        instance_count: u32,
        base_vertex: i32,
        base_instance: u32,
    ) -> Result<()> {
        if index_count == 0 || instance_count == 0 {
            return Ok(());
        }
        let (encoder, state) = self.parts()?;
        ready_pipeline(&state.pipeline)?;
        check_index_buffer(index_count, index_type, index_buffer, index_offset)?;
        let base_vertex = isize::try_from(base_vertex)
            .map_err(|_| Error::InvalidArgument("base vertex does not fit Metal's index type"))?;
        // SAFETY: a pipeline is bound and the index range lies inside its buffer.
        unsafe {
            encoder.drawIndexedPrimitives_indexCount_indexType_indexBuffer_indexBufferOffset_instanceCount_baseVertex_baseInstance(
                primitive.to_mtl(),
                nsu(index_count),
                index_type.to_mtl(),
                index_buffer.raw(),
                nsu_u64(index_offset),
                nsu(instance_count),
                base_vertex,
                nsu(base_instance),
            );
        }
        bump(&mut state.stats.draws);
        Ok(())
    }

    /// Draw, reading the vertex and instance counts from `indirect_buffer`.
    ///
    /// Metal reads one `MTLDrawPrimitivesIndirectArguments` — vertex count,
    /// instance count, vertex start, base instance — from `indirect_offset`. A
    /// zero count on the GPU issues nothing, exactly as a zero count passed
    /// directly does.
    ///
    /// The counts are only known to the GPU, so the vertex fetches cannot be
    /// bounds-checked the way an explicit count allows: a count in the buffer
    /// that is larger than the bound vertex buffers reaches past them. What is
    /// checked here is that the argument itself is aligned and inside the buffer,
    /// and that a pipeline is bound.
    ///
    /// # Errors
    ///
    /// [`Error::MissingBinding`] when no pipeline is bound,
    /// [`Error::InvalidArgument`] when the offset is not four-byte aligned, and
    /// [`Error::OutOfBounds`] when the arguments reach past the buffer.
    #[expect(
        unsafe_code,
        reason = "drawPrimitives:indirectBuffer:indirectBufferOffset: is unsafe in objc2-metal"
    )]
    pub fn draw_primitives_indirect(
        &mut self,
        primitive: PrimitiveType,
        indirect_buffer: &Buffer,
        indirect_offset: u64,
    ) -> Result<()> {
        let (encoder, state) = self.parts()?;
        ready_pipeline(&state.pipeline)?;
        check_indirect_arguments(
            indirect_buffer,
            indirect_offset,
            INDIRECT_PRIMITIVES_ARGS_LEN,
        )?;
        // SAFETY: a pipeline is bound, and the argument struct the GPU reads at
        // `indirect_offset` was checked to lie inside the bound buffer.
        unsafe {
            encoder.drawPrimitives_indirectBuffer_indirectBufferOffset(
                primitive.to_mtl(),
                indirect_buffer.raw(),
                nsu_u64(indirect_offset),
            );
        }
        bump(&mut state.stats.draws);
        Ok(())
    }

    /// Draw with indices, reading the counts from `indirect_buffer`.
    ///
    /// Metal reads one `MTLDrawIndexedPrimitivesIndirectArguments` — index
    /// count, instance count, first index, base vertex, base instance — from
    /// `indirect_offset`.
    ///
    /// As with [`RenderEncoder::draw_primitives_indirect`], the counts are on
    /// the GPU, so neither the index list nor the vertex fetches can be
    /// bounds-checked; only the argument itself and the alignment of the index
    /// offset are. Counts written into `indirect_buffer` by a compute pass are
    /// the normal case here, and are why this crate cannot check them.
    ///
    /// # Errors
    ///
    /// [`Error::MissingBinding`] when no pipeline is bound,
    /// [`Error::InvalidArgument`] when either offset is misaligned, and
    /// [`Error::OutOfBounds`] when the arguments or the first index reach past
    /// their buffer.
    #[expect(
        unsafe_code,
        reason = "drawIndexedPrimitives:indexType:indexBuffer:indexBufferOffset:indirectBuffer:indirectBufferOffset: is unsafe in objc2-metal"
    )]
    pub fn draw_indexed_primitives_indirect(
        &mut self,
        primitive: PrimitiveType,
        index_type: IndexType,
        index_buffer: &Buffer,
        index_offset: u64,
        indirect_buffer: &Buffer,
        indirect_offset: u64,
    ) -> Result<()> {
        let (encoder, state) = self.parts()?;
        ready_pipeline(&state.pipeline)?;
        // One index is enough to prove the offset is aligned and inside the
        // buffer; the count that would size the real range is on the GPU.
        check_index_buffer(1, index_type, index_buffer, index_offset)?;
        check_indirect_arguments(indirect_buffer, indirect_offset, INDIRECT_INDEXED_ARGS_LEN)?;
        // SAFETY: a pipeline is bound, the index offset lies inside the index
        // buffer on an index boundary, and the argument struct the GPU reads at
        // `indirect_offset` was checked to lie inside its buffer.
        unsafe {
            encoder.drawIndexedPrimitives_indexType_indexBuffer_indexBufferOffset_indirectBuffer_indirectBufferOffset(
                primitive.to_mtl(),
                index_type.to_mtl(),
                index_buffer.raw(),
                nsu_u64(index_offset),
                indirect_buffer.raw(),
                nsu_u64(indirect_offset),
            );
        }
        bump(&mut state.stats.draws);
        Ok(())
    }

    /// Publish everything this pass has encoded so far to any encoder that
    /// waits on `fence`.
    ///
    /// This is the barrier half of a D3D12 resource barrier: the draw or
    /// dispatch recorded before the update is ordered before whatever an encoder
    /// that waits on the same fence records after it.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when the pass has already ended.
    pub fn update_fence(&mut self, fence: &Fence) -> Result<()> {
        self.raw_encoder()?
            .updateFence_afterStages(fence.raw(), ALL_RENDER_STAGES);
        Ok(())
    }

    /// Hold everything this pass encodes from here until `fence` is updated.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when the pass has already ended.
    pub fn wait_for_fence(&mut self, fence: &Fence) -> Result<()> {
        self.raw_encoder()?
            .waitForFence_beforeStages(fence.raw(), ALL_RENDER_STAGES);
        Ok(())
    }
}

impl fmt::Debug for RenderEncoder<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RenderEncoder")
            .field("width", &self.state.target.width)
            .field("height", &self.state.target.height)
            .field("stats", &self.state.stats)
            .finish_non_exhaustive()
    }
}

impl Drop for RenderEncoder<'_> {
    fn drop(&mut self) {
        self.finish();
    }
}

/// Which shader stage an argument belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    Vertex,
    Fragment,
}

impl Stage {
    fn slots_mut(self, state: &mut State) -> &mut [Slot] {
        match self {
            Self::Vertex => &mut state.vertex,
            Self::Fragment => &mut state.fragment,
        }
    }
}

/// The range of vertex indices one indexed draw reaches.
///
/// A range is a promise about data the CPU does not read at draw time: draw
/// validation bounds every vertex fetch by [`IndexRange::max`] instead of
/// scanning the index list, which is what keeps an indexed draw O(1). The
/// promise is therefore only as good as the way the range was obtained, and the
/// fields are private so that every way of making one is listed here:
///
/// * [`IndexRange::of_u16`] and [`IndexRange::of_u32`], computed from the same
///   CPU-side index list the caller is about to upload. A renderer that builds
///   its index list on the CPU gets the range for free from that pass.
/// * [`RenderEncoder::draw_indexed_primitives_scan`], which reads the indices
///   back from a `Shared` index buffer.
/// * [`RingBuffer::alloc_indices_u16`](crate::ring::RingBuffer::alloc_indices_u16)
///   and
///   [`RingBuffer::alloc_indices_u32`](crate::ring::RingBuffer::alloc_indices_u32),
///   which upload the list and return the range for those exact bytes, so the
///   two cannot diverge.
///
/// [`IndexRange::from_raw`] is the escape hatch for an index list that is
/// already on the GPU and cannot be read back on the CPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexRange {
    /// Smallest vertex index in the index list.
    min: u32,
    /// Largest vertex index in the index list.
    max: u32,
}

impl IndexRange {
    /// The range named by `indices`, read on the CPU.
    ///
    /// O(n) in the index count, over a list the renderer already built: the
    /// range is derived from the same indices that are about to be uploaded, so
    /// it costs no readback and no GPU-side scan of the index buffer.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when `indices` is empty: a draw of zero
    /// indices reaches no vertex, and a range over nothing would have to state
    /// bounds it cannot derive.
    pub fn of_u16(indices: &[u16]) -> Result<Self> {
        let min = indices.iter().copied().min().ok_or_else(empty_indices)?;
        let max = indices.iter().copied().max().ok_or_else(empty_indices)?;
        Ok(Self {
            min: u32::from(min),
            max: u32::from(max),
        })
    }

    /// The range named by `indices`, read on the CPU.
    ///
    /// As [`IndexRange::of_u16`], for 32-bit indices.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when `indices` is empty.
    pub fn of_u32(indices: &[u32]) -> Result<Self> {
        let min = indices.iter().copied().min().ok_or_else(empty_indices)?;
        let max = indices.iter().copied().max().ok_or_else(empty_indices)?;
        Ok(Self { min, max })
    }

    /// A range stated by the caller, for an index list the CPU cannot read.
    ///
    /// # Safety
    ///
    /// Every index the draw reads from the index buffer must be within
    /// `min..=max`, `min` must not be greater than `max`, and no `base_vertex`
    /// the draw passes may make the smallest reached vertex negative. Draw
    /// validation trusts these three facts: an understated range lets the GPU
    /// fetch vertices before `min` or past `max`, outside the bytes bound at
    /// that vertex slot.
    ///
    /// Prefer [`IndexRange::of_u16`], [`IndexRange::of_u32`], or
    /// [`RingBuffer::alloc_indices_u16`](crate::ring::RingBuffer::alloc_indices_u16)
    /// and
    /// [`RingBuffer::alloc_indices_u32`](crate::ring::RingBuffer::alloc_indices_u32),
    /// which cannot state a wrong range.
    #[expect(
        unsafe_code,
        reason = "stating a range for an index list the CPU cannot read is the caller's promise"
    )]
    pub unsafe fn from_raw(min: u32, max: u32) -> Self {
        Self { min, max }
    }

    /// Smallest vertex index the draw reaches.
    pub fn min(self) -> u32 {
        self.min
    }

    /// Largest vertex index the draw reaches.
    pub fn max(self) -> u32 {
        self.max
    }
}

/// The error both index-scanning constructors report for an empty list.
fn empty_indices() -> Error {
    Error::InvalidArgument("an index range needs at least one index")
}

/// The bound pipeline's metadata, or the error a draw reports without one.
fn ready_pipeline(pipeline: &Option<Arc<PipelineInfo>>) -> Result<&Arc<PipelineInfo>> {
    pipeline
        .as_ref()
        .ok_or(Error::MissingBinding("render pipeline"))
}

/// Check that the pipeline agrees with the pass attachments Metal will bind it
/// to.
fn validate_pipeline(target: &PassTarget, pipeline: &PipelineInfo) -> Result<()> {
    if pipeline.sample_count != target.sample_count {
        return Err(Error::InvalidArgument(
            "pipeline sample count does not match the render pass",
        ));
    }
    if pipeline.depth_format != target.depth_format {
        return Err(Error::InvalidArgument(
            "pipeline depth format does not match the render pass",
        ));
    }
    if pipeline.stencil_format != target.stencil_format {
        return Err(Error::InvalidArgument(
            "pipeline stencil format does not match the render pass",
        ));
    }
    for index in 0..MAX_COLOR_ATTACHMENTS {
        let pass_format = target.color_formats.get(index).copied().flatten();
        let pipeline_format = pipeline.color_formats.get(index).copied().flatten();
        if pass_format != pipeline_format {
            return Err(Error::InvalidArgument(
                "pipeline colour format does not match the render pass",
            ));
        }
    }
    Ok(())
}

/// Check that every fetch of `pipeline` reaches only bytes that are bound.
fn check_fetches(
    fetches: &[VertexFetch],
    slots: &[Slot],
    vertex_start: u64,
    vertex_count: u64,
    base_instance: u64,
    instance_count: u64,
) -> Result<()> {
    for fetch in fetches {
        let index = u32::try_from(fetch.buffer_index).map_err(|_| {
            Error::InvalidArgument("pipeline fetches from a buffer slot Metal does not have")
        })?;
        let slot = usize::try_from(index)
            .ok()
            .and_then(|slot| slots.get(slot))
            .ok_or(Error::InvalidArgument(
                "pipeline fetches from a buffer slot Metal does not have",
            ))?;
        let (offset, len) = slot.extent().ok_or(Error::MissingBindingAt {
            what: "vertex fetch buffer",
            index,
        })?;
        let (first, count) = if fetch.per_instance {
            (base_instance, instance_count)
        } else {
            (vertex_start, vertex_count)
        };
        if count == 0 {
            continue;
        }
        let last = first.saturating_add(count - 1);
        let end = last
            .saturating_mul(fetch.stride)
            .saturating_add(fetch.fetch_end);
        check_range("vertex fetch", offset, end, len)?;
    }
    Ok(())
}

/// Check the index range against the index buffer, and that reading it on the
/// CPU (which [`scan_indices`] does) would be aligned.
fn check_index_buffer(
    index_count: u32,
    index_type: IndexType,
    index_buffer: &Buffer,
    index_offset: u64,
) -> Result<()> {
    let size = index_type.size();
    if !index_offset.is_multiple_of(size) {
        return Err(Error::InvalidArgument(
            "index offset must be a multiple of the index size",
        ));
    }
    let bytes = u64::from(index_count).saturating_mul(size);
    check_range("index buffer", index_offset, bytes, index_buffer.len)
}

/// Check that the indirect draw arguments the GPU will read are aligned and
/// inside `buffer`.
fn check_indirect_arguments(buffer: &Buffer, offset: u64, len: u64) -> Result<()> {
    if !offset.is_multiple_of(INDIRECT_ARGS_ALIGNMENT) {
        return Err(Error::InvalidArgument(
            "indirect draw arguments must be four-byte aligned",
        ));
    }
    check_range("indirect draw arguments", offset, len, buffer.len)
}

/// Check an indexed draw's vertex fetches and report the element count to use.
fn check_indexed_vertices(
    fetches: &[VertexFetch],
    slots: &[Slot],
    vertex_range: IndexRange,
    base_vertex: i32,
    base_instance: u64,
    instance_count: u64,
) -> Result<u64> {
    let lowest = i64::from(base_vertex) + i64::from(vertex_range.min);
    if lowest < 0 {
        return Err(Error::InvalidArgument(
            "indexed draw reaches a negative vertex index",
        ));
    }
    let highest = i64::from(base_vertex) + i64::from(vertex_range.max);
    let vertex_count = u64::try_from(highest.saturating_add(1))
        .map_err(|_| Error::InvalidArgument("indexed draw vertex range is too large"))?;
    check_fetches(
        fetches,
        slots,
        0,
        vertex_count,
        base_instance,
        instance_count,
    )?;
    Ok(vertex_count)
}

/// Read the index list and return the range of vertex indices it names.
#[expect(unsafe_code, reason = "reading a shared buffer's contents")]
fn scan_indices(
    index_count: u32,
    index_type: IndexType,
    index_buffer: &Buffer,
    index_offset: u64,
    restarts: bool,
) -> Result<IndexRange> {
    if index_buffer.raw().storageMode() != MTLStorageMode::Shared {
        return Err(Error::InvalidArgument(
            "scanning indices needs a buffer in shared storage",
        ));
    }
    let len = usize::try_from(index_buffer.len)
        .map_err(|_| Error::InvalidArgument("index buffer is too large to scan"))?;
    let start = usize::try_from(index_offset)
        .map_err(|_| Error::InvalidArgument("index offset is too large to scan"))?;
    let bytes = usize::try_from(
        u64::from(index_count)
            .saturating_mul(index_type.size())
            .min(index_buffer.len),
    )
    .map_err(|_| Error::InvalidArgument("index range is too large to scan"))?;
    let end = start.saturating_add(bytes).min(len);
    let contents = index_buffer.raw().contents();
    // SAFETY: a shared `MTLBuffer` maps its whole `length` and `contents` points
    // at it; `len` is that length, so the slice never leaves the allocation.
    let all: &[u8] = unsafe { std::slice::from_raw_parts(contents.as_ptr().cast::<u8>(), len) };
    let region = all.get(start..end).ok_or(Error::OutOfBounds {
        what: "index buffer",
        start: index_offset,
        len: u64::from(index_count).saturating_mul(index_type.size()),
        limit: index_buffer.len,
    })?;
    let (min, max) = match index_type {
        IndexType::U16 => {
            let indices: &[u16] = bytemuck::try_cast_slice(region).map_err(|_| {
                Error::InvalidArgument("index buffer contents are not 16-bit aligned")
            })?;
            let used = || {
                let indices = indices.iter().copied();
                indices.filter(|index| !restarts || *index != u16::MAX)
            };
            (used().min().map(u32::from), used().max().map(u32::from))
        }
        IndexType::U32 => {
            let indices: &[u32] = bytemuck::try_cast_slice(region).map_err(|_| {
                Error::InvalidArgument("index buffer contents are not 32-bit aligned")
            })?;
            let used = || {
                let indices = indices.iter().copied();
                indices.filter(|index| !restarts || *index != u32::MAX)
            };
            (used().min(), used().max())
        }
    };
    match (min, max) {
        (Some(min), Some(max)) => Ok(IndexRange { min, max }),
        _ => Err(Error::InvalidArgument("index buffer holds no indices")),
    }
}

fn argument_index(index: u32, limit: u32, what: &'static str) -> Result<usize> {
    if index >= limit {
        return Err(Error::InvalidArgument(what));
    }
    usize::try_from(index).map_err(|_| Error::InvalidArgument(what))
}

/// Copy `bytes` into a buffer whose address is four-byte aligned.
pub(crate) fn aligned_copy(bytes: &[u8]) -> Vec<u32> {
    let mut words = vec![0_u32; bytes.len().div_ceil(4)];
    if let Some(destination) =
        bytemuck::cast_slice_mut::<u32, u8>(&mut words).get_mut(..bytes.len())
    {
        destination.copy_from_slice(bytes);
    }
    words
}

/// Whether `pointer` satisfies Metal's four-byte alignment for inline arguments.
pub(crate) fn alignment_ok(pointer: *const u8) -> bool {
    let address = pointer as usize;
    address.is_multiple_of(align_of::<u32>())
}

fn nsu(value: u32) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}

fn nsu_u64(value: u64) -> usize {
    usize::try_from(value).unwrap_or(usize::MAX)
}

/// Count one collected statistic without ever overflowing.
fn bump(counter: &mut u32) {
    *counter = counter.saturating_add(1);
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::{
        ColorAttachment, ColorLoad, CullMode, IndexRange, IndexType, PrimitiveType,
        RenderPassDescriptor, StoreAction, begin,
    };
    use crate::blit;
    use crate::buffer::{Buffer, StorageMode};
    use crate::command::{CommandBuffer, FramesInFlight};
    use crate::device::Device;
    use crate::error::Error;
    use crate::library::{CompileOptions, Library};
    use crate::pipeline::{
        ColorAttachment as PipelineColorAttachment, RenderPipelineDescriptor, RenderPipelineState,
        VertexAttribute, VertexBufferLayout, VertexDescriptor, VertexFormat,
    };
    use crate::ring::RingBuffer;
    use crate::sync::Fence;
    use crate::texture::{PixelFormat, Texture, TextureDescriptor, TextureUsage};

    const WIDTH: u32 = 4;
    const HEIGHT: u32 = 4;
    /// One BGRA8 pixel.
    const PIXEL: usize = 4;
    /// Bytes between consecutive vertices: `packed_float2` position plus
    /// `packed_float4` colour.
    const STRIDE: u64 = 24;

    /// A fullscreen triangle at the centre colour, read through a vertex
    /// descriptor of `float2` position (attribute 0) and `float4` colour
    /// (attribute 1).
    const SHADER: &str = r"
        #include <metal_stdlib>
        using namespace metal;

        struct VertexIn {
            float2 position [[attribute(0)]];
            float4 color [[attribute(1)]];
        };

        struct VertexOut {
            float4 position [[position]];
            float4 color;
        };

        vertex VertexOut vertex_main(VertexIn in [[stage_in]]) {
            VertexOut out;
            out.position = float4(in.position, 0.0, 1.0);
            out.color = in.color;
            return out;
        }

        fragment float4 fragment_main(VertexOut frag [[stage_in]]) {
            return frag.color;
        }
    ";

    /// Position and colour of the three vertices, six `f32` each.
    const TRIANGLE: [f32; 18] = [
        -1.0, -1.0, 1.0, 0.0, 0.0, 1.0, //
        3.0, -1.0, 1.0, 0.0, 0.0, 1.0, //
        -1.0, 3.0, 1.0, 0.0, 0.0, 1.0,
    ];

    struct TestGpu {
        device: Device,
        library: Library,
    }

    impl TestGpu {
        fn new() -> Option<Self> {
            let device = Device::system_default().ok()?;
            let library = Library::from_source(&device, SHADER, &CompileOptions::default()).ok()?;
            Some(Self { device, library })
        }

        /// An uncommitted command buffer. The queue is dropped on purpose: a
        /// command buffer retains the queue it came from.
        fn command_buffer(&self) -> CommandBuffer {
            self.device
                .new_command_queue()
                .expect("a command queue")
                .command_buffer()
                .expect("a command buffer")
        }

        fn submit(&self, command_buffer: CommandBuffer) {
            let committed = command_buffer.commit();
            committed.wait_until_completed();
            assert!(
                committed.error().is_none(),
                "the command buffer failed: {:?}",
                committed.error()
            );
        }

        fn texture(&self, format: PixelFormat) -> Texture {
            self.texture_with_size(format, WIDTH, HEIGHT)
        }

        fn texture_with_size(&self, format: PixelFormat, width: u32, height: u32) -> Texture {
            Texture::new(
                &self.device,
                &TextureDescriptor::new(width, height, format)
                    .with_usage(TextureUsage::RENDER_TARGET | TextureUsage::SHADER_READ),
            )
            .expect("a render target texture")
        }

        fn buffer(&self, bytes: &[u8]) -> Buffer {
            Buffer::with_data(&self.device, bytes, StorageMode::Shared).expect("a shared buffer")
        }

        /// A pipeline writing colour attachment 0 as `format`, fed by the
        /// vertex descriptor `SHADER` declares.
        fn pipeline(&self, format: PixelFormat) -> RenderPipelineState {
            let descriptor = RenderPipelineDescriptor::new(
                self.library
                    .function("vertex_main")
                    .expect("vertex entry point"),
            )
            .with_fragment_function(
                self.library
                    .function("fragment_main")
                    .expect("fragment entry point"),
            )
            .with_vertex_descriptor(
                VertexDescriptor::new()
                    .with_layout(VertexBufferLayout::new(0, STRIDE))
                    .with_attribute(VertexAttribute::new(VertexFormat::Float2, 0, 0))
                    .with_attribute(VertexAttribute::new(VertexFormat::Float4, 8, 0)),
            )
            .with_color_attachment(0, PipelineColorAttachment::new(format));
            RenderPipelineState::new(&self.device, &descriptor).expect("a render pipeline")
        }
    }

    /// Every pixel of a shared texture, row by row.
    fn read_pixels(texture: &Texture) -> Vec<u8> {
        let width = usize::try_from(texture.width()).expect("width fits usize");
        let height = usize::try_from(texture.height()).expect("height fits usize");
        let row = width * PIXEL;
        let mut pixels = vec![0_u8; row * height];
        texture
            .get_bytes(
                0,
                0,
                0,
                texture.width(),
                texture.height(),
                &mut pixels,
                u32::try_from(row).expect("row fits u32"),
            )
            .expect("readback");
        pixels
    }

    /// One BGRA8 pixel of a `WIDTH`-wide readback.
    fn pixel(pixels: &[u8], x: u32, y: u32) -> [u8; 4] {
        let offset = (usize::try_from(y).expect("y") * usize::try_from(WIDTH).expect("width")
            + usize::try_from(x).expect("x"))
            * PIXEL;
        [
            pixels[offset],
            pixels[offset + 1],
            pixels[offset + 2],
            pixels[offset + 3],
        ]
    }

    /// Clear to a colour whose channels land exactly on their byte values.
    const CLEAR_RED: f32 = 17.0 / 255.0;
    const CLEAR_GREEN: f32 = 68.0 / 255.0;
    const CLEAR_BLUE: f32 = 187.0 / 255.0;

    fn clear_pass(texture: &Texture) -> RenderPassDescriptor<'_> {
        let mut pass = RenderPassDescriptor::new();
        pass.push_color(ColorAttachment::new(texture).with_load(ColorLoad::Clear {
            red: CLEAR_RED,
            green: CLEAR_GREEN,
            blue: CLEAR_BLUE,
            alpha: 1.0,
        }))
        .expect("one colour attachment");
        pass
    }

    #[test]
    fn clear_pass_writes_the_clear_colour() {
        let Some(gpu) = TestGpu::new() else {
            return;
        };
        let texture = gpu.texture(PixelFormat::Bgra8Unorm);
        let pass = clear_pass(&texture);
        let command_buffer = gpu.command_buffer();
        begin(&command_buffer, &pass)
            .expect("a render encoder")
            .end();
        gpu.submit(command_buffer);
        let pixels = read_pixels(&texture);
        let expected = [187, 68, 17, 255];
        assert_eq!(pixels.len(), (WIDTH * HEIGHT) as usize * PIXEL);
        for (index, chunk) in pixels.as_chunks::<PIXEL>().0.iter().enumerate() {
            assert_eq!(chunk, &expected, "pixel {index} holds the clear colour");
        }
    }

    #[test]
    fn fullscreen_triangle_draws_its_vertex_colour() {
        let Some(gpu) = TestGpu::new() else {
            return;
        };
        let texture = gpu.texture(PixelFormat::Bgra8Unorm);
        let vertices = gpu.buffer(bytemuck::cast_slice(&TRIANGLE));
        let pipeline = gpu.pipeline(PixelFormat::Bgra8Unorm);
        let pass = clear_pass(&texture);
        let command_buffer = gpu.command_buffer();
        {
            let mut encoder = begin(&command_buffer, &pass).expect("a render encoder");
            encoder.set_pipeline(&pipeline).expect("pipeline");
            encoder
                .set_vertex_buffer(0, &vertices, 0)
                .expect("vertex buffer");
            encoder
                .draw_primitives(PrimitiveType::Triangle, 0, 3, 1, 0)
                .expect("draw");
            assert_eq!(encoder.end().draws, 1);
        }
        gpu.submit(command_buffer);
        let pixels = read_pixels(&texture);
        let centre = pixel(&pixels, WIDTH / 2, HEIGHT / 2);
        assert_eq!(centre, [0, 0, 255, 255], "the centre pixel is red");
    }

    #[test]
    fn a_second_encoder_on_one_command_buffer_is_rejected() {
        let Some(gpu) = TestGpu::new() else {
            return;
        };
        let texture = gpu.texture(PixelFormat::Bgra8Unorm);
        let pass = clear_pass(&texture);
        let command_buffer = gpu.command_buffer();
        let encoder = begin(&command_buffer, &pass).expect("a render encoder");
        let error = blit::begin(&command_buffer)
            .expect_err("a blit encoder cannot nest under a render encoder");
        assert_eq!(
            error,
            Error::InvalidArgument("a command buffer holds one encoder at a time")
        );
        drop(encoder);
        blit::begin(&command_buffer)
            .expect("the render encoder released its claim on drop")
            .end();
    }

    #[test]
    fn draw_without_a_pipeline_is_a_missing_binding() {
        let Some(gpu) = TestGpu::new() else {
            return;
        };
        let texture = gpu.texture(PixelFormat::Bgra8Unorm);
        let pass = clear_pass(&texture);
        let command_buffer = gpu.command_buffer();
        let mut encoder = begin(&command_buffer, &pass).expect("a render encoder");
        let error = encoder
            .draw_primitives(PrimitiveType::Triangle, 0, 3, 1, 0)
            .expect_err("no pipeline is bound");
        assert_eq!(error, Error::MissingBinding("render pipeline"));
    }

    #[test]
    fn draw_without_a_vertex_buffer_reports_the_slot() {
        let Some(gpu) = TestGpu::new() else {
            return;
        };
        let texture = gpu.texture(PixelFormat::Bgra8Unorm);
        let pipeline = gpu.pipeline(PixelFormat::Bgra8Unorm);
        let pass = clear_pass(&texture);
        let command_buffer = gpu.command_buffer();
        let mut encoder = begin(&command_buffer, &pass).expect("a render encoder");
        encoder.set_pipeline(&pipeline).expect("pipeline");
        let error = encoder
            .draw_primitives(PrimitiveType::Triangle, 0, 3, 1, 0)
            .expect_err("no vertex buffer is bound");
        assert_eq!(
            error,
            Error::MissingBindingAt {
                what: "vertex fetch buffer",
                index: 0,
            }
        );
    }

    #[test]
    fn vertex_count_past_the_buffer_is_out_of_bounds() {
        let Some(gpu) = TestGpu::new() else {
            return;
        };
        let texture = gpu.texture(PixelFormat::Bgra8Unorm);
        let vertices = gpu.buffer(bytemuck::cast_slice(&TRIANGLE));
        let pipeline = gpu.pipeline(PixelFormat::Bgra8Unorm);
        let pass = clear_pass(&texture);
        let command_buffer = gpu.command_buffer();
        let mut encoder = begin(&command_buffer, &pass).expect("a render encoder");
        encoder.set_pipeline(&pipeline).expect("pipeline");
        encoder
            .set_vertex_buffer(0, &vertices, 0)
            .expect("vertex buffer");
        let error = encoder
            .draw_primitives(PrimitiveType::Triangle, 0, 4, 1, 0)
            .expect_err("the fourth vertex is past the buffer");
        assert_eq!(
            error,
            Error::OutOfBounds {
                what: "vertex fetch",
                start: 0,
                len: 4 * STRIDE,
                limit: 3 * STRIDE,
            }
        );
    }

    #[test]
    #[expect(
        unsafe_code,
        reason = "the only way to state a range without an index list is the raw constructor"
    )]
    fn misaligned_index_offset_is_invalid() {
        let Some(gpu) = TestGpu::new() else {
            return;
        };
        let texture = gpu.texture(PixelFormat::Bgra8Unorm);
        let vertices = gpu.buffer(bytemuck::cast_slice(&TRIANGLE));
        let indices = gpu.buffer(&[0, 0, 1, 0, 2, 0]);
        let pipeline = gpu.pipeline(PixelFormat::Bgra8Unorm);
        let pass = clear_pass(&texture);
        let command_buffer = gpu.command_buffer();
        let mut encoder = begin(&command_buffer, &pass).expect("a render encoder");
        encoder.set_pipeline(&pipeline).expect("pipeline");
        encoder
            .set_vertex_buffer(0, &vertices, 0)
            .expect("vertex buffer");
        // SAFETY: the buffer holds exactly the indices 0, 1, 2 below.
        let range = unsafe { IndexRange::from_raw(0, 2) };
        let error = encoder
            .draw_indexed_primitives(
                PrimitiveType::Triangle,
                3,
                IndexType::U16,
                &indices,
                1,
                range,
                1,
                0,
                0,
            )
            .expect_err("a 16-bit index offset of 1 is misaligned");
        assert_eq!(
            error,
            Error::InvalidArgument("index offset must be a multiple of the index size")
        );
    }

    #[test]
    #[expect(
        unsafe_code,
        reason = "the test states a deliberately wrong range, which no checked constructor allows"
    )]
    fn index_range_past_the_vertex_buffer_is_out_of_bounds() {
        let Some(gpu) = TestGpu::new() else {
            return;
        };
        let texture = gpu.texture(PixelFormat::Bgra8Unorm);
        let vertices = gpu.buffer(bytemuck::cast_slice(&TRIANGLE));
        let indices = gpu.buffer(&[0, 0, 1, 0, 2, 0]);
        let pipeline = gpu.pipeline(PixelFormat::Bgra8Unorm);
        let pass = clear_pass(&texture);
        let command_buffer = gpu.command_buffer();
        let mut encoder = begin(&command_buffer, &pass).expect("a render encoder");
        encoder.set_pipeline(&pipeline).expect("pipeline");
        encoder
            .set_vertex_buffer(0, &vertices, 0)
            .expect("vertex buffer");
        // SAFETY: this range is *not* honest about the three indices the
        // buffer holds; the draw is expected to reject it, not to issue it.
        let range = unsafe { IndexRange::from_raw(0, 10) };
        let error = encoder
            .draw_indexed_primitives(
                PrimitiveType::Triangle,
                3,
                IndexType::U16,
                &indices,
                0,
                range,
                1,
                0,
                0,
            )
            .expect_err("vertex 10 is past the buffer");
        assert!(
            matches!(
                error,
                Error::OutOfBounds {
                    what: "vertex fetch",
                    ..
                }
            ),
            "expected an out-of-bounds vertex fetch, got {error:?}"
        );
    }

    #[test]
    fn indexed_draw_scans_the_index_buffer() {
        let Some(gpu) = TestGpu::new() else {
            return;
        };
        let texture = gpu.texture(PixelFormat::Bgra8Unorm);
        let vertices = gpu.buffer(bytemuck::cast_slice(&TRIANGLE));
        let indices = gpu.buffer(&[0, 0, 1, 0, 2, 0]);
        let pipeline = gpu.pipeline(PixelFormat::Bgra8Unorm);
        let pass = clear_pass(&texture);
        let command_buffer = gpu.command_buffer();
        {
            let mut encoder = begin(&command_buffer, &pass).expect("a render encoder");
            encoder.set_pipeline(&pipeline).expect("pipeline");
            encoder
                .set_vertex_buffer(0, &vertices, 0)
                .expect("vertex buffer");
            encoder
                .draw_indexed_primitives_scan(
                    PrimitiveType::Triangle,
                    3,
                    IndexType::U16,
                    &indices,
                    0,
                    1,
                    0,
                    0,
                )
                .expect("indexed draw");
            assert_eq!(encoder.end().draws, 1);
        }
        gpu.submit(command_buffer);
        let pixels = read_pixels(&texture);
        let centre = pixel(&pixels, WIDTH / 2, HEIGHT / 2);
        assert_eq!(centre, [0, 0, 255, 255], "the centre pixel is red");
    }

    #[test]
    fn pipeline_colour_format_mismatch_is_invalid() {
        let Some(gpu) = TestGpu::new() else {
            return;
        };
        let texture = gpu.texture(PixelFormat::Bgra8Unorm);
        let pipeline = gpu.pipeline(PixelFormat::Rgba8Unorm);
        let pass = clear_pass(&texture);
        let command_buffer = gpu.command_buffer();
        let mut encoder = begin(&command_buffer, &pass).expect("a render encoder");
        let error = encoder
            .set_pipeline(&pipeline)
            .expect_err("an RGBA8 pipeline cannot write a BGRA8 attachment");
        assert_eq!(
            error,
            Error::InvalidArgument("pipeline colour format does not match the render pass")
        );
    }

    #[test]
    fn inline_bytes_over_four_kilobytes_are_rejected() {
        let Some(gpu) = TestGpu::new() else {
            return;
        };
        let texture = gpu.texture(PixelFormat::Bgra8Unorm);
        let pass = clear_pass(&texture);
        let command_buffer = gpu.command_buffer();
        let mut encoder = begin(&command_buffer, &pass).expect("a render encoder");
        let error = encoder
            .set_vertex_bytes(0, &[0_u8; 4097])
            .expect_err("4097 bytes is past Metal's 4 KB limit");
        assert_eq!(
            error,
            Error::InvalidArgument("inline argument data exceeds Metal's 4 KB limit")
        );
        encoder
            .set_vertex_bytes(0, &[0_u8; 4096])
            .expect("4096 bytes is exactly the limit");
    }

    #[test]
    fn rebinding_the_same_pipeline_is_skipped() {
        let Some(gpu) = TestGpu::new() else {
            return;
        };
        let texture = gpu.texture(PixelFormat::Bgra8Unorm);
        let pipeline = gpu.pipeline(PixelFormat::Bgra8Unorm);
        let pass = clear_pass(&texture);
        let command_buffer = gpu.command_buffer();
        let mut encoder = begin(&command_buffer, &pass).expect("a render encoder");
        encoder.set_pipeline(&pipeline).expect("pipeline");
        encoder.set_pipeline(&pipeline).expect("the same pipeline");
        let stats = encoder.end();
        assert_eq!(stats.pipeline_switches, 1, "Metal saw one pipeline binding");
        assert_eq!(stats.redundant_skipped, 1, "the second binding was skipped");
    }

    #[test]
    fn rebinding_the_same_vertex_buffer_is_skipped() {
        let Some(gpu) = TestGpu::new() else {
            return;
        };
        let texture = gpu.texture(PixelFormat::Bgra8Unorm);
        let vertices = gpu.buffer(bytemuck::cast_slice(&TRIANGLE));
        let pass = clear_pass(&texture);
        let command_buffer = gpu.command_buffer();
        let mut encoder = begin(&command_buffer, &pass).expect("a render encoder");
        encoder
            .set_vertex_buffer(0, &vertices, 0)
            .expect("vertex buffer");
        encoder
            .set_vertex_buffer(0, &vertices, 0)
            .expect("the same binding");
        // The second call compares the buffer's address and offset, so it is
        // skipped without Metal seeing it.
        assert_eq!(encoder.stats().redundant_skipped, 1);
    }

    #[test]
    fn pipeline_created_after_begin_is_usable_from_a_cache() {
        let Some(gpu) = TestGpu::new() else {
            return;
        };
        let texture = gpu.texture(PixelFormat::Bgra8Unorm);
        let vertices = gpu.buffer(bytemuck::cast_slice(&TRIANGLE));
        let mut cache: HashMap<PixelFormat, RenderPipelineState> = HashMap::new();

        let pass = clear_pass(&texture);
        let first = gpu.command_buffer();
        {
            let mut encoder = begin(&first, &pass).expect("a render encoder");
            // Inserting into the cache while the pass is recording is exactly
            // what an encoder borrowing the pipeline would have forbidden.
            if let std::collections::hash_map::Entry::Vacant(slot) =
                cache.entry(PixelFormat::Bgra8Unorm)
            {
                slot.insert(gpu.pipeline(PixelFormat::Bgra8Unorm));
            }
            encoder
                .set_pipeline(
                    cache
                        .get(&PixelFormat::Bgra8Unorm)
                        .expect("cached pipeline"),
                )
                .expect("pipeline");
            encoder
                .set_vertex_buffer(0, &vertices, 0)
                .expect("vertex buffer");
            encoder
                .draw_primitives(PrimitiveType::Triangle, 0, 3, 1, 0)
                .expect("draw");
            assert_eq!(encoder.end().draws, 1);
        }
        gpu.submit(first);

        // The pipeline outlives the pass that first bound it, so a second pass
        // can reuse the cached entry and still validate its draws.
        let pass = clear_pass(&texture);
        let second = gpu.command_buffer();
        {
            let mut encoder = begin(&second, &pass).expect("a render encoder");
            encoder
                .set_pipeline(
                    cache
                        .get(&PixelFormat::Bgra8Unorm)
                        .expect("cached pipeline"),
                )
                .expect("pipeline");
            encoder
                .set_vertex_buffer(0, &vertices, 0)
                .expect("vertex buffer");
            encoder
                .draw_primitives(PrimitiveType::Triangle, 0, 3, 1, 0)
                .expect("draw");
            assert_eq!(encoder.end().draws, 1);
        }
        gpu.submit(second);

        let pixels = read_pixels(&texture);
        assert_eq!(
            pixel(&pixels, WIDTH / 2, HEIGHT / 2),
            [0, 0, 255, 255],
            "both draws landed the vertex colour"
        );
    }

    #[test]
    fn pass_without_attachments_is_invalid() {
        let Some(gpu) = TestGpu::new() else {
            return;
        };
        let pass = RenderPassDescriptor::new();
        let command_buffer = gpu.command_buffer();
        let error = begin(&command_buffer, &pass).expect_err("a pass needs an attachment");
        assert_eq!(
            error,
            Error::InvalidArgument("a render pass needs at least one attachment, or a size")
        );
        let mut pass = RenderPassDescriptor::new();
        pass.set_size_without_attachments(16, 8, 4);
        begin(&command_buffer, &pass).expect("a size is enough");
    }

    #[test]
    fn attachments_of_different_sizes_are_invalid() {
        let Some(gpu) = TestGpu::new() else {
            return;
        };
        let texture = gpu.texture(PixelFormat::Bgra8Unorm);
        let small = gpu.texture_with_size(PixelFormat::Bgra8Unorm, 2, 2);
        let mut pass = clear_pass(&texture);
        pass.push_color(ColorAttachment::new(&small))
            .expect("a second colour attachment");
        let command_buffer = gpu.command_buffer();
        let error = begin(&command_buffer, &pass).expect_err("the sizes differ");
        assert_eq!(
            error,
            Error::InvalidArgument("render pass attachments differ in size")
        );
    }

    #[test]
    fn depth_format_attachment_is_rejected_as_a_colour_target() {
        let Some(gpu) = TestGpu::new() else {
            return;
        };
        let depth = gpu.texture(PixelFormat::Depth32Float);
        let mut pass = RenderPassDescriptor::new();
        pass.push_color(ColorAttachment::new(&depth))
            .expect("a colour attachment");
        let command_buffer = gpu.command_buffer();
        let error = begin(&command_buffer, &pass).expect_err("a depth format cannot be colour");
        assert_eq!(
            error,
            Error::InvalidArgument("colour attachment uses a depth or stencil format")
        );
    }

    #[test]
    fn attachment_without_render_target_usage_is_invalid() {
        let Some(gpu) = TestGpu::new() else {
            return;
        };
        // The default descriptor asks for SHADER_READ only.
        let texture = Texture::new(
            &gpu.device,
            &TextureDescriptor::new(WIDTH, HEIGHT, PixelFormat::Bgra8Unorm),
        )
        .expect("a sampleable texture");
        assert!(!texture.usage().contains(TextureUsage::RENDER_TARGET));

        let pass = clear_pass(&texture);
        let command_buffer = gpu.command_buffer();
        let error =
            begin(&command_buffer, &pass).expect_err("a sampleable texture cannot be a target");
        assert_eq!(
            error,
            Error::InvalidArgument(
                "colour attachment texture was not created with RENDER_TARGET usage"
            )
        );
    }

    #[test]
    fn default_state_is_not_resent() {
        let Some(gpu) = TestGpu::new() else {
            return;
        };
        let texture = gpu.texture(PixelFormat::Bgra8Unorm);
        let pass = clear_pass(&texture);
        let command_buffer = gpu.command_buffer();
        let mut encoder = begin(&command_buffer, &pass).expect("a render encoder");
        encoder.set_cull_mode(CullMode::None).expect("cull mode");
        encoder
            .set_scissor(0, 0, WIDTH, HEIGHT)
            .expect("full scissor");
        encoder
            .set_viewport(0.0, 0.0, f64::from(WIDTH), f64::from(HEIGHT), 0.0, 1.0)
            .expect("full viewport");
        let stats = encoder.end();
        assert_eq!(
            stats.redundant_skipped, 3,
            "all three match Metal's defaults"
        );
        assert_eq!(stats.draws, 0);
    }

    #[test]
    fn scissor_outside_the_attachment_is_clamped() {
        let Some(gpu) = TestGpu::new() else {
            return;
        };
        let texture = gpu.texture(PixelFormat::Bgra8Unorm);
        let pass = clear_pass(&texture);
        let command_buffer = gpu.command_buffer();
        let mut encoder = begin(&command_buffer, &pass).expect("a render encoder");
        encoder
            .set_scissor(1, 1, 4096, 4096)
            .expect("clamped scissor");
        assert_eq!(
            encoder.stats().redundant_skipped,
            0,
            "1,1,3,3 is not the default"
        );
    }

    #[test]
    fn index_range_comes_from_the_index_list() {
        // Deliberately unordered: the range is the min and the max, not the
        // ends of the list.
        assert_eq!(
            IndexRange::of_u16(&[2, 0, 1]).map(|range| (range.min(), range.max())),
            Ok((0, 2))
        );
        assert_eq!(
            IndexRange::of_u32(&[7, 9, 8, 9]).map(|range| (range.min(), range.max())),
            Ok((7, 9))
        );
        assert_eq!(
            IndexRange::of_u16(&[4]).map(|range| (range.min(), range.max())),
            Ok((4, 4))
        );
        assert_eq!(
            IndexRange::of_u32(&[u32::MAX]).map(|range| (range.min(), range.max())),
            Ok((u32::MAX, u32::MAX))
        );
        assert_eq!(
            IndexRange::of_u16(&[]),
            Err(Error::InvalidArgument(
                "an index range needs at least one index"
            ))
        );
        assert_eq!(
            IndexRange::of_u32(&[]),
            Err(Error::InvalidArgument(
                "an index range needs at least one index"
            ))
        );
    }

    #[test]
    fn ring_allocated_indices_draw_a_triangle() {
        let Some(gpu) = TestGpu::new() else {
            return;
        };
        let texture = gpu.texture(PixelFormat::Bgra8Unorm);
        let vertices = gpu.buffer(bytemuck::cast_slice(&TRIANGLE));
        let pipeline = gpu.pipeline(PixelFormat::Bgra8Unorm);

        // One frame in flight, so the slot the ring writes into is the slot the
        // command buffer reads from.
        let frames = FramesInFlight::new(1).expect("one frame in flight");
        let mut slot = frames.acquire();
        let mut ring = RingBuffer::new(&gpu.device, 256, 1).expect("a one-frame ring");
        ring.begin_frame(&slot).expect("the acquired slot");
        let indices: [u16; 3] = [0, 1, 2];
        let (alloc, range) = ring
            .alloc_indices_u16(&indices)
            .expect("the indices fit the ring");
        assert_eq!((range.min(), range.max()), (0, 2));
        assert_eq!(alloc.len, 6, "three 16-bit indices");

        // What the ring uploaded is what the range describes.
        let mut uploaded = [0u8; 6];
        ring.buffer()
            .read(alloc.offset, &mut uploaded)
            .expect("a readback of the ring region");
        assert_eq!(&uploaded[..], bytemuck::cast_slice::<u16, u8>(&indices));

        let pass = clear_pass(&texture);
        let command_buffer = gpu.command_buffer();
        {
            let mut encoder = begin(&command_buffer, &pass).expect("a render encoder");
            encoder.set_pipeline(&pipeline).expect("pipeline");
            encoder
                .set_vertex_buffer(0, &vertices, 0)
                .expect("vertex buffer");
            encoder
                .draw_indexed_primitives(
                    PrimitiveType::Triangle,
                    3,
                    IndexType::U16,
                    ring.buffer(),
                    alloc.offset,
                    range,
                    1,
                    0,
                    0,
                )
                .expect("an indexed draw from the ring");
            assert_eq!(encoder.end().draws, 1);
        }
        slot.signal_on_completion(&command_buffer);
        gpu.submit(command_buffer);
        drop(slot);

        let pixels = read_pixels(&texture);
        assert_eq!(
            pixel(&pixels, WIDTH / 2, HEIGHT / 2),
            [0, 0, 255, 255],
            "the centre pixel is red"
        );
    }

    #[test]
    fn zero_counts_issue_nothing() {
        let Some(gpu) = TestGpu::new() else {
            return;
        };
        let texture = gpu.texture(PixelFormat::Bgra8Unorm);
        let pass = clear_pass(&texture);
        let command_buffer = gpu.command_buffer();
        let mut encoder = begin(&command_buffer, &pass).expect("a render encoder");
        encoder
            .draw_primitives(PrimitiveType::Triangle, 0, 0, 1, 0)
            .expect("zero vertices is a no-op without a pipeline");
        assert_eq!(encoder.end().draws, 0);
    }

    /// A pass that clears every texture it is given to the standard colour.
    fn mrt_pass<'a>(textures: &'a [Texture]) -> RenderPassDescriptor<'a> {
        let mut pass = RenderPassDescriptor::new();
        for texture in textures {
            pass.push_color(ColorAttachment::new(texture).with_load(ColorLoad::Clear {
                red: CLEAR_RED,
                green: CLEAR_GREEN,
                blue: CLEAR_BLUE,
                alpha: 1.0,
            }))
            .expect("a colour attachment");
        }
        pass
    }

    #[test]
    fn eight_colour_attachments_take_one_draw_and_a_ninth_is_rejected() {
        let Some(gpu) = TestGpu::new() else {
            return;
        };
        let textures: Vec<Texture> = (0..8)
            .map(|_| gpu.texture(PixelFormat::Bgra8Unorm))
            .collect();
        let mut pass = mrt_pass(&textures);
        assert!(
            matches!(
                pass.push_color(ColorAttachment::new(&textures[0])),
                Err(Error::InvalidArgument(_))
            ),
            "a ninth colour attachment must be rejected"
        );

        let mut descriptor = RenderPipelineDescriptor::new(
            gpu.library
                .function("vertex_main")
                .expect("vertex entry point"),
        )
        .with_fragment_function(
            gpu.library
                .function("fragment_main")
                .expect("fragment entry point"),
        )
        .with_vertex_descriptor(
            VertexDescriptor::new()
                .with_layout(VertexBufferLayout::new(0, STRIDE))
                .with_attribute(VertexAttribute::new(VertexFormat::Float2, 0, 0))
                .with_attribute(VertexAttribute::new(VertexFormat::Float4, 8, 0)),
        );
        for index in 0..textures.len() {
            descriptor = descriptor.with_color_attachment(
                index,
                PipelineColorAttachment::new(PixelFormat::Bgra8Unorm),
            );
        }
        let pipeline = RenderPipelineState::new(&gpu.device, &descriptor).expect("an MRT pipeline");
        let vertices = gpu.buffer(bytemuck::cast_slice(&TRIANGLE));
        let command_buffer = gpu.command_buffer();
        {
            let mut encoder = begin(&command_buffer, &pass).expect("a render encoder");
            encoder.set_pipeline(&pipeline).expect("pipeline");
            encoder
                .set_vertex_buffer(0, &vertices, 0)
                .expect("vertex buffer");
            encoder
                .draw_primitives(PrimitiveType::Triangle, 0, 3, 1, 0)
                .expect("one draw into eight attachments");
            assert_eq!(encoder.end().draws, 1);
        }
        gpu.submit(command_buffer);

        let cleared = [187, 68, 17, 255];
        for (index, texture) in textures.iter().enumerate().skip(1) {
            let pixels = read_pixels(texture);
            assert_eq!(
                pixel(&pixels, WIDTH / 2, HEIGHT / 2),
                cleared,
                "attachment {index} did not take the clear colour"
            );
        }
        assert_eq!(
            pixel(&read_pixels(&textures[0]), WIDTH / 2, HEIGHT / 2),
            [0, 0, 255, 255],
            "the draw did not reach attachment 0"
        );
    }

    #[test]
    fn a_multisampled_pass_resolves_into_the_single_sample_texture() {
        let Some(gpu) = TestGpu::new() else {
            return;
        };
        let samples = Texture::new(
            &gpu.device,
            &TextureDescriptor::new(WIDTH, HEIGHT, PixelFormat::Bgra8Unorm)
                .with_storage_mode(crate::texture::StorageMode::Private)
                .with_usage(TextureUsage::RENDER_TARGET)
                .with_sample_count(4),
        )
        .expect("a 4x MSAA colour texture");
        let resolved = gpu.texture(PixelFormat::Bgra8Unorm);
        let mut pass = RenderPassDescriptor::new();
        pass.push_color(
            ColorAttachment::new(&samples)
                .with_load(ColorLoad::Clear {
                    red: CLEAR_RED,
                    green: CLEAR_GREEN,
                    blue: CLEAR_BLUE,
                    alpha: 1.0,
                })
                .with_resolve_texture(&resolved),
        )
        .expect("one resolving colour attachment");
        let command_buffer = gpu.command_buffer();
        begin(&command_buffer, &pass)
            .expect("a multisampled encoder")
            .end();
        gpu.submit(command_buffer);

        let pixels = read_pixels(&resolved);
        for index in 0..(WIDTH * HEIGHT) {
            let start = usize::try_from(index * 4).expect("offset");
            assert_eq!(
                &pixels[start..start + 4],
                &[187, 68, 17, 255],
                "resolved pixel {index} is not the clear colour"
            );
        }
    }

    #[test]
    fn a_resolve_texture_is_checked_against_its_attachment() {
        let Some(gpu) = TestGpu::new() else {
            return;
        };
        let single = gpu.texture(PixelFormat::Bgra8Unorm);
        let samples = Texture::new(
            &gpu.device,
            &TextureDescriptor::new(WIDTH, HEIGHT, PixelFormat::Bgra8Unorm)
                .with_storage_mode(crate::texture::StorageMode::Private)
                .with_usage(TextureUsage::RENDER_TARGET)
                .with_sample_count(4),
        )
        .expect("a 4x MSAA colour texture");

        // A single-sample attachment has nothing to resolve.
        let single_resolve = gpu.texture(PixelFormat::Bgra8Unorm);
        let mut pass = RenderPassDescriptor::new();
        pass.push_color(ColorAttachment::new(&single).with_resolve_texture(&single_resolve))
            .expect("attachment");
        assert!(matches!(pass.validate(), Err(Error::InvalidArgument(_))));

        // A resolve target of another format.
        let other_format = gpu.texture(PixelFormat::Rgba8Unorm);
        let mut pass = RenderPassDescriptor::new();
        pass.push_color(ColorAttachment::new(&samples).with_resolve_texture(&other_format))
            .expect("attachment");
        assert!(matches!(pass.validate(), Err(Error::InvalidArgument(_))));

        // A resolve target of another size.
        let small = gpu.texture_with_size(PixelFormat::Bgra8Unorm, WIDTH / 2, HEIGHT / 2);
        let mut pass = RenderPassDescriptor::new();
        pass.push_color(ColorAttachment::new(&samples).with_resolve_texture(&small))
            .expect("attachment");
        assert!(matches!(pass.validate(), Err(Error::InvalidArgument(_))));

        // A resolve target that is not a render target.
        let unrenderable = Texture::new(
            &gpu.device,
            &TextureDescriptor::new(WIDTH, HEIGHT, PixelFormat::Bgra8Unorm),
        )
        .expect("a shader-read texture");
        let mut pass = RenderPassDescriptor::new();
        pass.push_color(ColorAttachment::new(&samples).with_resolve_texture(&unrenderable))
            .expect("attachment");
        assert!(matches!(pass.validate(), Err(Error::InvalidArgument(_))));

        // A resolve store action with nothing to resolve.
        let mut pass = RenderPassDescriptor::new();
        pass.push_color(ColorAttachment::new(&samples).with_store(StoreAction::MultisampleResolve))
            .expect("attachment");
        assert!(matches!(pass.validate(), Err(Error::InvalidArgument(_))));
    }

    #[test]
    fn the_instanced_draw_carries_the_plain_draw_count() {
        let Some(gpu) = TestGpu::new() else {
            return;
        };
        let texture = gpu.texture(PixelFormat::Bgra8Unorm);
        let vertices = gpu.buffer(bytemuck::cast_slice(&TRIANGLE));
        let pipeline = gpu.pipeline(PixelFormat::Bgra8Unorm);
        let pass = clear_pass(&texture);
        let command_buffer = gpu.command_buffer();
        {
            let mut encoder = begin(&command_buffer, &pass).expect("a render encoder");
            encoder.set_pipeline(&pipeline).expect("pipeline");
            encoder
                .set_vertex_buffer(0, &vertices, 0)
                .expect("vertex buffer");
            encoder
                .draw_primitives_instanced(PrimitiveType::Triangle, 0, 3, 2, 0)
                .expect("an instanced draw");
            assert_eq!(encoder.end().draws, 1);
        }
        gpu.submit(command_buffer);
        assert_eq!(
            pixel(&read_pixels(&texture), WIDTH / 2, HEIGHT / 2),
            [0, 0, 255, 255],
            "the instanced draw did not cover the centre pixel"
        );
    }

    #[test]
    fn indirect_draws_check_their_arguments_and_issue_one_draw() {
        let Some(gpu) = TestGpu::new() else {
            return;
        };
        let texture = gpu.texture(PixelFormat::Bgra8Unorm);
        let vertices = gpu.buffer(bytemuck::cast_slice(&TRIANGLE));
        // Zeroed arguments mean a zero vertex and instance count, so the GPU
        // issues nothing: this test is about the validation around the call.
        let arguments = gpu.buffer(&[0_u8; 20]);
        let indices = gpu.buffer(&[0_u8, 0, 1, 0, 2, 0]);
        let pipeline = gpu.pipeline(PixelFormat::Bgra8Unorm);
        let pass = clear_pass(&texture);
        let command_buffer = gpu.command_buffer();
        let mut encoder = begin(&command_buffer, &pass).expect("a render encoder");
        encoder.set_pipeline(&pipeline).expect("pipeline");
        encoder
            .set_vertex_buffer(0, &vertices, 0)
            .expect("vertex buffer");

        assert!(
            matches!(
                encoder.draw_primitives_indirect(PrimitiveType::Triangle, &arguments, 2),
                Err(Error::InvalidArgument(_))
            ),
            "a misaligned argument offset must be rejected"
        );
        assert!(
            matches!(
                encoder.draw_primitives_indirect(PrimitiveType::Triangle, &arguments, 8),
                Err(Error::OutOfBounds { .. })
            ),
            "arguments past the end of the buffer must be rejected"
        );
        encoder
            .draw_primitives_indirect(PrimitiveType::Triangle, &arguments, 0)
            .expect("an aligned indirect draw");

        assert!(
            matches!(
                encoder.draw_indexed_primitives_indirect(
                    PrimitiveType::Triangle,
                    IndexType::U16,
                    &indices,
                    1,
                    &arguments,
                    0
                ),
                Err(Error::InvalidArgument(_))
            ),
            "a misaligned index offset must be rejected"
        );
        encoder
            .draw_indexed_primitives_indirect(
                PrimitiveType::Triangle,
                IndexType::U16,
                &indices,
                0,
                &arguments,
                0,
            )
            .expect("an aligned indirect indexed draw");
        assert_eq!(encoder.end().draws, 2);
    }

    #[test]
    fn fences_order_a_render_pass_and_a_later_encoder() {
        let Some(gpu) = TestGpu::new() else {
            return;
        };
        let texture = gpu.texture(PixelFormat::Bgra8Unorm);
        let pass = clear_pass(&texture);
        let fence = Fence::new(&gpu.device).expect("a fence");
        let command_buffer = gpu.command_buffer();
        {
            let mut encoder = begin(&command_buffer, &pass).expect("a render encoder");
            encoder.update_fence(&fence).expect("update the fence");
            encoder.end();
        }
        {
            let mut encoder = command_buffer.compute_encoder().expect("a compute encoder");
            encoder.wait_for_fence(&fence).expect("wait on the fence");
            encoder.update_fence(&fence).expect("update the fence");
            encoder.end();
        }
        {
            let encoder = blit::begin(&command_buffer).expect("a blit encoder");
            encoder.wait_for_fence(&fence).expect("wait on the fence");
            encoder.end();
        }
        gpu.submit(command_buffer);
        assert_eq!(
            pixel(&read_pixels(&texture), 0, 0),
            [187, 68, 17, 255],
            "the fence changed what the pass rendered"
        );
    }
}
