//! Render passes and the render command encoder.
//!
//! A pass is described by a [`RenderPassDescriptor`] (up to eight colour
//! attachments, an optional depth attachment and an optional stencil
//! attachment). [`begin`] validates that description — attachment sizes, mip
//! levels, formats, sample counts — and only then asks Metal for an encoder.
//!
//! The returned [`RenderEncoder`] borrows the command buffer mutably, so no
//! second encoder can be opened and the buffer cannot be committed while the
//! pass is recording; dropping it ends the encoding. Every draw is checked
//! against the pipeline's vertex fetches and the buffers bound at those slots
//! before it is issued, because Metal answers a bad draw by reading outside a
//! resource or aborting the process rather than by returning an error.

use std::ffi::c_void;
use std::fmt;
use std::ptr::NonNull;

use bytemuck::Pod;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::{
    MTLBuffer, MTLClearColor, MTLCommandBuffer, MTLCommandEncoder, MTLCullMode, MTLIndexType,
    MTLLoadAction, MTLPrimitiveType, MTLRenderCommandEncoder, MTLRenderPassDescriptor, MTLResource,
    MTLScissorRect, MTLStorageMode, MTLStoreAction, MTLTexture, MTLTriangleFillMode, MTLViewport,
    MTLWinding,
};

use crate::buffer::Buffer;
use crate::command::CommandBuffer;
use crate::depth_stencil::DepthStencilState;
use crate::error::{Error, Result, check_range};
use crate::pipeline::{RenderPipelineState, VertexFetch};
use crate::sampler::SamplerState;
use crate::texture::{PixelFormat, Texture};

/// Colour attachments Metal allows in one render pass.
const MAX_COLOR_ATTACHMENTS: usize = 8;
/// Buffer arguments Metal guarantees per shader stage.
const MAX_BUFFER_SLOTS: u32 = 31;
/// Texture arguments Metal guarantees per shader stage. Every Metal feature
/// set documents at least 31, which is the limit this crate enforces.
const MAX_TEXTURE_SLOTS: u32 = 31;
/// Sampler arguments Metal guarantees per shader stage.
const MAX_SAMPLER_SLOTS: u32 = 16;
/// Largest payload `setVertexBytes`/`setFragmentBytes` accepts.
const MAX_INLINE_BYTES: usize = 4096;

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
}

impl StoreAction {
    fn to_mtl(self) -> MTLStoreAction {
        match self {
            Self::Store => MTLStoreAction::Store,
            Self::DontCare => MTLStoreAction::DontCare,
        }
    }
}

/// One colour attachment of a render pass.
#[derive(Clone, Copy)]
pub struct ColorAttachment<'a> {
    texture: &'a Texture,
    mip_level: u32,
    load: ColorLoad,
    store: StoreAction,
}

impl<'a> ColorAttachment<'a> {
    /// Attach `texture`, keeping its contents before and after the pass.
    pub fn new(texture: &'a Texture) -> Self {
        Self {
            texture,
            mip_level: 0,
            load: ColorLoad::Load,
            store: StoreAction::Store,
        }
    }

    /// Render into `mip_level` instead of the base level.
    pub fn with_mip_level(mut self, mip_level: u32) -> Self {
        self.mip_level = mip_level;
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
}

impl fmt::Debug for RenderPassDescriptor<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RenderPassDescriptor")
            .field("colors", &self.colors.len())
            .field("has_depth", &self.depth.is_some())
            .field("has_stencil", &self.stencil.is_some())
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
    let sample_count = u32::try_from(texture.raw().sampleCount()).unwrap_or(0);
    if sample_count == 0 {
        return Err(Error::InvalidArgument("attachment texture has no samples"));
    }
    Ok((width, height, sample_count))
}

impl RenderPassDescriptor<'_> {
    /// Check the description and fold it into the target every draw must match.
    fn validate(&self) -> Result<PassTarget> {
        if self.colors.is_empty() && self.depth.is_none() && self.stencil.is_none() {
            return Err(Error::InvalidArgument(
                "a render pass needs at least one attachment",
            ));
        }
        if self.colors.len() > MAX_COLOR_ATTACHMENTS {
            return Err(Error::InvalidArgument(
                "a render pass has at most eight colour attachments",
            ));
        }
        let mut target = PassTarget::empty();
        for (index, attachment) in self.colors.iter().enumerate() {
            if attachment.texture.format.is_depth() {
                return Err(Error::InvalidArgument(
                    "colour attachment uses a depth format",
                ));
            }
            let (width, height, samples) = extent(attachment.texture, attachment.mip_level)?;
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
    let colors = descriptor.colorAttachments();
    for (index, attachment) in pass.colors.iter().enumerate() {
        // SAFETY: `push_color` never lets `index` reach eight, and a render pass
        // descriptor always carries eight colour-attachment entries.
        let slot = unsafe { colors.objectAtIndexedSubscript(index) };
        let (action, color) = attachment.load.to_mtl();
        slot.setTexture(Some(attachment.texture.raw()));
        slot.setLevel(nsu(attachment.mip_level));
        slot.setLoadAction(action);
        slot.setStoreAction(attachment.store.to_mtl());
        slot.setClearColor(color);
    }
    if let Some(depth) = &pass.depth {
        let slot = descriptor.depthAttachment();
        let (action, clear) = depth.load.to_mtl();
        slot.setTexture(Some(depth.texture.raw()));
        slot.setLoadAction(action);
        slot.setStoreAction(depth.store.to_mtl());
        slot.setClearDepth(clear);
    }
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
/// The returned encoder borrows the command buffer mutably: no second encoder,
/// no blit encoder and no `commit` while it is alive.
///
/// # Errors
///
/// [`Error::InvalidArgument`] when the description is inconsistent (no
/// attachments, mismatched sizes or mip levels, a colour attachment with a
/// depth format, a depth attachment without one, a stencil attachment without
/// a stencil aspect), and [`Error::Creation`] when Metal refuses the encoder.
pub fn begin<'a>(
    command_buffer: &'a mut CommandBuffer,
    descriptor: &RenderPassDescriptor<'_>,
) -> Result<RenderEncoder<'a>> {
    let target = descriptor.validate()?;
    let metal = build_metal_descriptor(descriptor)?;
    // INTEGRATION: claim `CommandBuffer::begin_encoder()` here once that guard
    // lands, instead of reaching through `raw()`. The mutable borrow below is
    // what keeps a second encoder and `commit` out of scope until then.
    let raw = command_buffer
        .raw()
        .renderCommandEncoderWithDescriptor(&metal)
        .ok_or(Error::Creation("render command encoder"))?;
    Ok(RenderEncoder {
        raw: Some(raw),
        _command_buffer: command_buffer,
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

/// What is bound at one buffer argument slot.
#[derive(Clone, Copy, Default)]
struct Slot<'a> {
    buffer: Option<&'a Buffer>,
    offset: u64,
    /// Set when the slot holds inline bytes, whose extent is the copy's length.
    inline_len: Option<u64>,
}

impl Slot<'_> {
    /// Offset and length a fetch through this slot may read.
    fn extent(&self) -> Option<(u64, u64)> {
        match self.buffer {
            Some(buffer) => Some((self.offset, buffer.len)),
            None => self.inline_len.map(|len| (0, len)),
        }
    }
}

/// Every bit of encoder state worth tracking, kept apart from `raw` so the
/// encoder borrow and the state borrow are disjoint.
struct State<'a> {
    target: PassTarget,
    pipeline: Option<&'a RenderPipelineState>,
    depth_stencil: Option<&'a DepthStencilState>,
    vertex: [Slot<'a>; MAX_BUFFER_SLOTS as usize],
    fragment: [Slot<'a>; MAX_BUFFER_SLOTS as usize],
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
    /// Held only to keep the command buffer mutably borrowed for `'a`.
    _command_buffer: &'a mut CommandBuffer,
    state: State<'a>,
}

impl<'a> RenderEncoder<'a> {
    /// End the pass and report what it did.
    pub fn end(mut self) -> EncoderStats {
        self.finish();
        self.state.stats
    }

    /// What the pass has done so far.
    pub fn stats(&self) -> EncoderStats {
        self.state.stats
    }

    fn finish(&mut self) {
        if let Some(raw) = self.raw.take() {
            raw.endEncoding();
        }
    }

    fn encoder(&self) -> Result<&ProtocolObject<dyn MTLRenderCommandEncoder>> {
        self.raw
            .as_deref()
            .ok_or(Error::InvalidArgument("render encoder already ended"))
    }

    fn parts(&mut self) -> Result<(&ProtocolObject<dyn MTLRenderCommandEncoder>, &mut State<'a>)> {
        match self.raw.as_ref() {
            Some(raw) => Ok((raw, &mut self.state)),
            None => Err(Error::InvalidArgument("render encoder already ended")),
        }
    }

    /// Bind a render pipeline whose formats and sample count match this pass.
    ///
    /// The pipeline must outlive the pass: its vertex fetches are what every
    /// draw is validated against, so they are borrowed rather than copied.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when the pipeline's colour, depth or stencil
    /// formats or its sample count differ from the pass attachments. Metal
    /// aborts the process for that mismatch, so it is rejected here.
    pub fn set_pipeline(&mut self, pipeline: &'a RenderPipelineState) -> Result<()> {
        let (encoder, state) = self.parts()?;
        if state
            .pipeline
            .is_some_and(|current| std::ptr::eq(current, pipeline))
        {
            bump(&mut state.stats.redundant_skipped);
            return Ok(());
        }
        validate_pipeline(&state.target, pipeline)?;
        encoder.setRenderPipelineState(pipeline.raw());
        state.pipeline = Some(pipeline);
        bump(&mut state.stats.pipeline_switches);
        Ok(())
    }

    /// Bind `buffer` at vertex buffer slot `index`.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when `index` is not below Metal's 31 buffer
    /// slots, [`Error::OutOfBounds`] when `offset` is past the buffer's end.
    pub fn set_vertex_buffer(&mut self, index: u32, buffer: &'a Buffer, offset: u64) -> Result<()> {
        self.bind_buffer(Stage::Vertex, index, buffer, offset)
    }

    /// Bind `buffer` at fragment buffer slot `index`.
    ///
    /// # Errors
    ///
    /// As [`RenderEncoder::set_vertex_buffer`].
    pub fn set_fragment_buffer(
        &mut self,
        index: u32,
        buffer: &'a Buffer,
        offset: u64,
    ) -> Result<()> {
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
        buffer: &'a Buffer,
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
        let slots = stage.slots_mut(state);
        let slot = slots
            .get_mut(slot_index)
            .ok_or(Error::InvalidArgument("buffer argument index out of range"))?;
        if slot.inline_len.is_none()
            && slot.offset == offset
            && slot.buffer.is_some_and(|bound| std::ptr::eq(bound, buffer))
        {
            bump(&mut state.stats.redundant_skipped);
            return Ok(());
        }
        // SAFETY: `slot_index` is below Metal's 31 buffer slots and `offset` was
        // checked against the buffer length; the caller keeps `buffer` alive for
        // as long as the encoder borrows it.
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
        slot.buffer = Some(buffer);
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
    /// [`Error::InvalidArgument`] when `index` is not below Metal's 31 texture
    /// slots.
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
        let encoder = self.encoder()?;
        let slot_index = argument_index(index, MAX_TEXTURE_SLOTS, "texture argument index")?;
        // SAFETY: `slot_index` is below Metal's 31 texture slots and the caller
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
        let encoder = self.encoder()?;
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
    /// [`Error::InvalidArgument`] when a value is not finite, the extent is not
    /// positive, or the depth range is not `0 <= znear <= zfar <= 1`.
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
        if width <= 0.0 || height <= 0.0 {
            return Err(Error::InvalidArgument("viewport must have a positive size"));
        }
        if !(0.0..=1.0).contains(&znear) || !(0.0..=1.0).contains(&zfar) || znear > zfar {
            return Err(Error::InvalidArgument(
                "viewport depth range must satisfy 0 <= znear <= zfar <= 1",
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

    /// Bind a depth/stencil test state.
    ///
    /// Metal resets the depth bias and the stencil reference when this binds a
    /// different state, so the tracked values are reset to Metal's defaults
    /// here too. Binding the state that is already current is skipped
    /// entirely; that keeps the bias and reference values set since then, which
    /// is what callers mean by re-binding the same state.
    pub fn set_depth_stencil_state(&mut self, state_ref: &'a DepthStencilState) -> Result<()> {
        let (encoder, state) = self.parts()?;
        if state
            .depth_stencil
            .is_some_and(|current| std::ptr::eq(current, state_ref))
        {
            bump(&mut state.stats.redundant_skipped);
            return Ok(());
        }
        encoder.setDepthStencilState(Some(state_ref.raw()));
        state.depth_stencil = Some(state_ref);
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
        let encoder = self.encoder()?;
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
    /// list, which the caller already knows when it builds the list; it is what
    /// lets the vertex fetches be bounds-checked without reading the indices on
    /// the CPU. [`RenderEncoder::draw_indexed_primitives_scan`] computes it
    /// instead, at the cost of an O(n) pass over the buffer.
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
    /// buffer.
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
        let vertex_range = scan_indices(index_count, index_type, index_buffer, index_offset)?;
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
    fn slots_mut<'s, 'a>(self, state: &'s mut State<'a>) -> &'s mut [Slot<'a>] {
        match self {
            Self::Vertex => &mut state.vertex,
            Self::Fragment => &mut state.fragment,
        }
    }
}

/// The range of vertex indices one indexed draw reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexRange {
    /// Smallest vertex index in the index list.
    pub min: u32,
    /// Largest vertex index in the index list.
    pub max: u32,
}

impl IndexRange {
    /// A range spanning `min..=max`.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when `min > max`.
    pub fn new(min: u32, max: u32) -> Result<Self> {
        if min > max {
            return Err(Error::InvalidArgument("index range is empty"));
        }
        Ok(Self { min, max })
    }
}

fn ready_pipeline<'a>(
    pipeline: &Option<&'a RenderPipelineState>,
) -> Result<&'a RenderPipelineState> {
    pipeline
        .as_ref()
        .copied()
        .ok_or(Error::MissingBinding("render pipeline"))
}

/// Check that the pipeline agrees with the pass attachments Metal will bind it
/// to.
fn validate_pipeline(target: &PassTarget, pipeline: &RenderPipelineState) -> Result<()> {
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
    slots: &[Slot<'_>],
    vertex_start: u64,
    vertex_count: u64,
    base_instance: u64,
    instance_count: u64,
) -> Result<()> {
    for fetch in fetches {
        let slot = usize::try_from(fetch.buffer_index)
            .ok()
            .and_then(|index| slots.get(index))
            .ok_or(Error::InvalidArgument(
                "pipeline fetches from a buffer slot Metal does not have",
            ))?;
        let (offset, len) = slot
            .extent()
            .ok_or(Error::MissingBinding("vertex fetch buffer"))?;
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

/// Check an indexed draw's vertex fetches and report the element count to use.
fn check_indexed_vertices(
    fetches: &[VertexFetch],
    slots: &[Slot<'_>],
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
            (
                indices.iter().copied().min().map(u32::from),
                indices.iter().copied().max().map(u32::from),
            )
        }
        IndexType::U32 => {
            let indices: &[u32] = bytemuck::try_cast_slice(region).map_err(|_| {
                Error::InvalidArgument("index buffer contents are not 32-bit aligned")
            })?;
            (indices.iter().copied().min(), indices.iter().copied().max())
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
fn aligned_copy(bytes: &[u8]) -> Vec<u32> {
    let mut words = vec![0_u32; bytes.len().div_ceil(4)];
    if let Some(destination) = bytemuck::cast_slice_mut::<u32, u8>(&mut words).get_mut(..bytes.len())
    {
        destination.copy_from_slice(bytes);
    }
    words
}

/// Whether `pointer` satisfies Metal's four-byte alignment for inline arguments.
fn alignment_ok(pointer: *const u8) -> bool {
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
    use std::ffi::c_void;
    use std::ptr::NonNull;

    use objc2_foundation::NSString;
    use objc2_metal::{
        MTLBuffer, MTLCommandBuffer, MTLCommandQueue, MTLDevice, MTLLibrary, MTLOrigin,
        MTLPixelFormat, MTLRegion, MTLRenderPipelineDescriptor, MTLResourceOptions, MTLSize,
        MTLStorageMode, MTLTexture, MTLTextureDescriptor, MTLTextureType, MTLTextureUsage,
    };

    use super::{
        ColorAttachment, ColorLoad, CullMode, IndexRange, IndexType, PrimitiveType,
        RenderPassDescriptor, begin,
    };
    use crate::buffer::Buffer;
    use crate::command::{CommandBuffer, CommandQueue};
    use crate::device::Device;
    use crate::error::Error;
    use crate::pipeline::{RenderPipelineState, VertexFetch};
    use crate::texture::{PixelFormat, Texture};

    const WIDTH: u32 = 4;
    const HEIGHT: u32 = 4;
    /// One BGRA8 pixel.
    const PIXEL: usize = 4;

    /// A fullscreen triangle at the centre colour, fed from a vertex buffer of
    /// `packed_float2` position plus `packed_float4` colour (stride 24).
    const SHADER: &str = r"
        #include <metal_stdlib>
        using namespace metal;

        struct VertexIn {
            packed_float2 position;
            packed_float4 color;
        };

        struct VertexOut {
            float4 position [[position]];
            float4 color;
        };

        vertex VertexOut vertex_main(uint vid [[vertex_id]],
                                     const device VertexIn *vertices [[buffer(0)]]) {
            VertexOut out;
            out.position = float4(vertices[vid].position, 0.0, 1.0);
            out.color = vertices[vid].color;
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

    /// The stride and fetch extent `SHADER` reads, in bytes.
    const STRIDE: u64 = 24;

    fn fetches() -> Vec<VertexFetch> {
        vec![VertexFetch {
            buffer_index: 0,
            stride: STRIDE,
            per_instance: false,
            fetch_end: STRIDE,
        }]
    }

    struct TestGpu {
        device: Device,
        queue: CommandQueue,
    }

    impl TestGpu {
        fn new() -> Option<Self> {
            let device = Device::system_default().ok()?;
            let raw = device.raw().newCommandQueue()?;
            Some(Self {
                device,
                queue: CommandQueue { raw },
            })
        }

        fn command_buffer(&self) -> Option<CommandBuffer> {
            Some(CommandBuffer {
                raw: self.queue.raw().commandBuffer()?,
            })
        }

        fn submit(&self, command_buffer: &CommandBuffer) {
            command_buffer.raw().commit();
            command_buffer.raw().waitUntilCompleted();
            assert!(
                command_buffer.raw().error().is_none(),
                "the command buffer failed"
            );
        }

        #[expect(unsafe_code, reason = "objc2-metal setters for a test texture")]
        fn texture(&self, format: PixelFormat, width: u32, height: u32) -> Option<Texture> {
            let descriptor = MTLTextureDescriptor::new();
            descriptor.setTextureType(MTLTextureType::Type2D);
            descriptor.setPixelFormat(format.to_mtl());
            descriptor.setUsage(MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead);
            descriptor.setStorageMode(MTLStorageMode::Shared);
            // SAFETY: both extents are non-zero constants of this module.
            unsafe {
                descriptor.setWidth(usize::try_from(width).ok()?);
                descriptor.setHeight(usize::try_from(height).ok()?);
            }
            let raw = self.device.raw().newTextureWithDescriptor(&descriptor)?;
            Some(Texture {
                raw,
                width,
                height,
                format,
                mip_levels: 1,
            })
        }

        #[expect(unsafe_code, reason = "copying into a shared test buffer")]
        fn buffer(&self, bytes: &[u8]) -> Option<Buffer> {
            let len = bytes.len();
            let raw = self
                .device
                .raw()
                .newBufferWithLength_options(len, MTLResourceOptions::StorageModeShared)?;
            let destination = raw.contents().as_ptr().cast::<u8>();
            // SAFETY: the buffer is `len` bytes of shared storage and `bytes` is
            // `len` bytes long, so the copy stays inside both.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), destination, len) };
            Some(Buffer {
                raw,
                len: u64::try_from(len).ok()?,
            })
        }

        #[expect(
            unsafe_code,
            reason = "objc2-metal colour attachment subscript for a test pipeline"
        )]
        fn pipeline(
            &self,
            metal: MTLPixelFormat,
            shell: PixelFormat,
        ) -> Option<RenderPipelineState> {
            let library = self
                .device
                .raw()
                .newLibraryWithSource_options_error(&NSString::from_str(SHADER), None)
                .ok()?;
            let vertex = library.newFunctionWithName(&NSString::from_str("vertex_main"))?;
            let fragment = library.newFunctionWithName(&NSString::from_str("fragment_main"))?;
            let descriptor = MTLRenderPipelineDescriptor::new();
            descriptor.setVertexFunction(Some(&vertex));
            descriptor.setFragmentFunction(Some(&fragment));
            let attachments = descriptor.colorAttachments();
            // SAFETY: a render pipeline descriptor always has eight colour
            // attachments, and index zero is one of them.
            unsafe { attachments.objectAtIndexedSubscript(0) }.setPixelFormat(metal);
            let raw = self
                .device
                .raw()
                .newRenderPipelineStateWithDescriptor_error(&descriptor)
                .ok()?;
            Some(RenderPipelineState {
                raw,
                vertex_fetches: fetches(),
                color_formats: vec![Some(shell)],
                depth_format: None,
                stencil_format: None,
                sample_count: 1,
            })
        }
    }

    #[expect(unsafe_code, reason = "getBytes writes into a CPU slice")]
    fn read_pixels(texture: &Texture) -> Option<Vec<u8>> {
        let width = usize::try_from(texture.width()).ok()?;
        let height = usize::try_from(texture.height()).ok()?;
        let row = width.checked_mul(PIXEL)?;
        let mut pixels = vec![0_u8; row.checked_mul(height)?];
        let region = MTLRegion {
            origin: MTLOrigin { x: 0, y: 0, z: 0 },
            size: MTLSize {
                width,
                height,
                depth: 1,
            },
        };
        let pointer = NonNull::new(pixels.as_mut_ptr().cast::<c_void>())?;
        // SAFETY: the slice is `row * height` bytes and the region describes
        // exactly that many pixels of a shared texture.
        unsafe {
            texture
                .raw()
                .getBytes_bytesPerRow_fromRegion_mipmapLevel(pointer, row, region, 0);
        }
        Some(pixels)
    }

    fn pixel(pixels: &[u8], x: u32, y: u32) -> Option<[u8; 4]> {
        let width = usize::try_from(WIDTH).ok()?;
        let offset = usize::try_from(y)
            .ok()?
            .checked_mul(width)?
            .checked_add(usize::try_from(x).ok()?)?
            .checked_mul(PIXEL)?;
        let slice = pixels.get(offset..offset.checked_add(PIXEL)?)?;
        <[u8; 4]>::try_from(slice).ok()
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
        let Some(texture) = gpu.texture(PixelFormat::Bgra8Unorm, WIDTH, HEIGHT) else {
            return;
        };
        let pass = clear_pass(&texture);
        let mut command_buffer = gpu.command_buffer().expect("a command buffer");
        begin(&mut command_buffer, &pass)
            .expect("a render encoder")
            .end();
        gpu.submit(&command_buffer);
        let pixels = read_pixels(&texture).expect("readback");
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
        let Some(texture) = gpu.texture(PixelFormat::Bgra8Unorm, WIDTH, HEIGHT) else {
            return;
        };
        let Some(vertices) = gpu.buffer(bytemuck::cast_slice(&TRIANGLE)) else {
            return;
        };
        let Some(pipeline) = gpu.pipeline(MTLPixelFormat::BGRA8Unorm, PixelFormat::Bgra8Unorm)
        else {
            return;
        };
        let pass = clear_pass(&texture);
        let mut command_buffer = gpu.command_buffer().expect("a command buffer");
        {
            let mut encoder = begin(&mut command_buffer, &pass).expect("a render encoder");
            encoder.set_pipeline(&pipeline).expect("pipeline");
            encoder
                .set_vertex_buffer(0, &vertices, 0)
                .expect("vertex buffer");
            encoder
                .draw_primitives(PrimitiveType::Triangle, 0, 3, 1, 0)
                .expect("draw");
            assert_eq!(encoder.end().draws, 1);
        }
        gpu.submit(&command_buffer);
        let pixels = read_pixels(&texture).expect("readback");
        let centre = pixel(&pixels, WIDTH / 2, HEIGHT / 2).expect("centre pixel");
        assert_eq!(centre, [0, 0, 255, 255], "the centre pixel is red");
    }

    #[test]
    fn draw_without_a_pipeline_is_a_missing_binding() {
        let Some(gpu) = TestGpu::new() else {
            return;
        };
        let Some(texture) = gpu.texture(PixelFormat::Bgra8Unorm, WIDTH, HEIGHT) else {
            return;
        };
        let pass = clear_pass(&texture);
        let mut command_buffer = gpu.command_buffer().expect("a command buffer");
        let mut encoder = begin(&mut command_buffer, &pass).expect("a render encoder");
        let error = encoder
            .draw_primitives(PrimitiveType::Triangle, 0, 3, 1, 0)
            .expect_err("no pipeline is bound");
        assert_eq!(error, Error::MissingBinding("render pipeline"));
    }

    #[test]
    fn draw_without_a_vertex_buffer_is_a_missing_binding() {
        let Some(gpu) = TestGpu::new() else {
            return;
        };
        let Some(texture) = gpu.texture(PixelFormat::Bgra8Unorm, WIDTH, HEIGHT) else {
            return;
        };
        let Some(pipeline) = gpu.pipeline(MTLPixelFormat::BGRA8Unorm, PixelFormat::Bgra8Unorm)
        else {
            return;
        };
        let pass = clear_pass(&texture);
        let mut command_buffer = gpu.command_buffer().expect("a command buffer");
        let mut encoder = begin(&mut command_buffer, &pass).expect("a render encoder");
        encoder.set_pipeline(&pipeline).expect("pipeline");
        let error = encoder
            .draw_primitives(PrimitiveType::Triangle, 0, 3, 1, 0)
            .expect_err("no vertex buffer is bound");
        assert_eq!(error, Error::MissingBinding("vertex fetch buffer"));
    }

    #[test]
    fn vertex_count_past_the_buffer_is_out_of_bounds() {
        let Some(gpu) = TestGpu::new() else {
            return;
        };
        let Some(texture) = gpu.texture(PixelFormat::Bgra8Unorm, WIDTH, HEIGHT) else {
            return;
        };
        let Some(vertices) = gpu.buffer(bytemuck::cast_slice(&TRIANGLE)) else {
            return;
        };
        let Some(pipeline) = gpu.pipeline(MTLPixelFormat::BGRA8Unorm, PixelFormat::Bgra8Unorm)
        else {
            return;
        };
        let pass = clear_pass(&texture);
        let mut command_buffer = gpu.command_buffer().expect("a command buffer");
        let mut encoder = begin(&mut command_buffer, &pass).expect("a render encoder");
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
    fn misaligned_index_offset_is_invalid() {
        let Some(gpu) = TestGpu::new() else {
            return;
        };
        let Some(texture) = gpu.texture(PixelFormat::Bgra8Unorm, WIDTH, HEIGHT) else {
            return;
        };
        let Some(vertices) = gpu.buffer(bytemuck::cast_slice(&TRIANGLE)) else {
            return;
        };
        let Some(indices) = gpu.buffer(&[0, 0, 1, 0, 2, 0]) else {
            return;
        };
        let Some(pipeline) = gpu.pipeline(MTLPixelFormat::BGRA8Unorm, PixelFormat::Bgra8Unorm)
        else {
            return;
        };
        let pass = clear_pass(&texture);
        let mut command_buffer = gpu.command_buffer().expect("a command buffer");
        let mut encoder = begin(&mut command_buffer, &pass).expect("a render encoder");
        encoder.set_pipeline(&pipeline).expect("pipeline");
        encoder
            .set_vertex_buffer(0, &vertices, 0)
            .expect("vertex buffer");
        let range = IndexRange::new(0, 2).expect("a vertex range");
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
    fn index_range_past_the_vertex_buffer_is_out_of_bounds() {
        let Some(gpu) = TestGpu::new() else {
            return;
        };
        let Some(texture) = gpu.texture(PixelFormat::Bgra8Unorm, WIDTH, HEIGHT) else {
            return;
        };
        let Some(vertices) = gpu.buffer(bytemuck::cast_slice(&TRIANGLE)) else {
            return;
        };
        let Some(indices) = gpu.buffer(&[0, 0, 1, 0, 2, 0]) else {
            return;
        };
        let Some(pipeline) = gpu.pipeline(MTLPixelFormat::BGRA8Unorm, PixelFormat::Bgra8Unorm)
        else {
            return;
        };
        let pass = clear_pass(&texture);
        let mut command_buffer = gpu.command_buffer().expect("a command buffer");
        let mut encoder = begin(&mut command_buffer, &pass).expect("a render encoder");
        encoder.set_pipeline(&pipeline).expect("pipeline");
        encoder
            .set_vertex_buffer(0, &vertices, 0)
            .expect("vertex buffer");
        let range = IndexRange::new(0, 10).expect("a vertex range");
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
        let Some(texture) = gpu.texture(PixelFormat::Bgra8Unorm, WIDTH, HEIGHT) else {
            return;
        };
        let Some(vertices) = gpu.buffer(bytemuck::cast_slice(&TRIANGLE)) else {
            return;
        };
        let Some(indices) = gpu.buffer(&[0, 0, 1, 0, 2, 0]) else {
            return;
        };
        let Some(pipeline) = gpu.pipeline(MTLPixelFormat::BGRA8Unorm, PixelFormat::Bgra8Unorm)
        else {
            return;
        };
        let pass = clear_pass(&texture);
        let mut command_buffer = gpu.command_buffer().expect("a command buffer");
        {
            let mut encoder = begin(&mut command_buffer, &pass).expect("a render encoder");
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
        gpu.submit(&command_buffer);
        let pixels = read_pixels(&texture).expect("readback");
        let centre = pixel(&pixels, WIDTH / 2, HEIGHT / 2).expect("centre pixel");
        assert_eq!(centre, [0, 0, 255, 255], "the centre pixel is red");
    }

    #[test]
    fn pipeline_colour_format_mismatch_is_invalid() {
        let Some(gpu) = TestGpu::new() else {
            return;
        };
        let Some(texture) = gpu.texture(PixelFormat::Bgra8Unorm, WIDTH, HEIGHT) else {
            return;
        };
        let Some(pipeline) = gpu.pipeline(MTLPixelFormat::RGBA8Unorm, PixelFormat::Rgba8Unorm)
        else {
            return;
        };
        let pass = clear_pass(&texture);
        let mut command_buffer = gpu.command_buffer().expect("a command buffer");
        let mut encoder = begin(&mut command_buffer, &pass).expect("a render encoder");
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
        let Some(texture) = gpu.texture(PixelFormat::Bgra8Unorm, WIDTH, HEIGHT) else {
            return;
        };
        let pass = clear_pass(&texture);
        let mut command_buffer = gpu.command_buffer().expect("a command buffer");
        let mut encoder = begin(&mut command_buffer, &pass).expect("a render encoder");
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
        let Some(texture) = gpu.texture(PixelFormat::Bgra8Unorm, WIDTH, HEIGHT) else {
            return;
        };
        let Some(pipeline) = gpu.pipeline(MTLPixelFormat::BGRA8Unorm, PixelFormat::Bgra8Unorm)
        else {
            return;
        };
        let pass = clear_pass(&texture);
        let mut command_buffer = gpu.command_buffer().expect("a command buffer");
        let mut encoder = begin(&mut command_buffer, &pass).expect("a render encoder");
        encoder.set_pipeline(&pipeline).expect("pipeline");
        encoder.set_pipeline(&pipeline).expect("the same pipeline");
        let stats = encoder.end();
        assert_eq!(stats.pipeline_switches, 1, "Metal saw one pipeline binding");
        assert_eq!(stats.redundant_skipped, 1, "the second binding was skipped");
    }

    #[test]
    fn pass_without_attachments_is_invalid() {
        let Some(gpu) = TestGpu::new() else {
            return;
        };
        let pass = RenderPassDescriptor::new();
        let mut command_buffer = gpu.command_buffer().expect("a command buffer");
        let error = begin(&mut command_buffer, &pass).expect_err("a pass needs an attachment");
        assert_eq!(
            error,
            Error::InvalidArgument("a render pass needs at least one attachment")
        );
    }

    #[test]
    fn attachments_of_different_sizes_are_invalid() {
        let Some(gpu) = TestGpu::new() else {
            return;
        };
        let Some(texture) = gpu.texture(PixelFormat::Bgra8Unorm, WIDTH, HEIGHT) else {
            return;
        };
        let Some(small) = gpu.texture(PixelFormat::Bgra8Unorm, 2, 2) else {
            return;
        };
        let mut pass = clear_pass(&texture);
        pass.push_color(ColorAttachment::new(&small))
            .expect("a second colour attachment");
        let mut command_buffer = gpu.command_buffer().expect("a command buffer");
        let error = begin(&mut command_buffer, &pass).expect_err("the sizes differ");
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
        let Some(depth) = gpu.texture(PixelFormat::Depth32Float, WIDTH, HEIGHT) else {
            return;
        };
        let mut pass = RenderPassDescriptor::new();
        pass.push_color(ColorAttachment::new(&depth))
            .expect("a colour attachment");
        let mut command_buffer = gpu.command_buffer().expect("a command buffer");
        let error = begin(&mut command_buffer, &pass).expect_err("a depth format cannot be colour");
        assert_eq!(
            error,
            Error::InvalidArgument("colour attachment uses a depth format")
        );
    }

    #[test]
    fn default_state_is_not_resent() {
        let Some(gpu) = TestGpu::new() else {
            return;
        };
        let Some(texture) = gpu.texture(PixelFormat::Bgra8Unorm, WIDTH, HEIGHT) else {
            return;
        };
        let pass = clear_pass(&texture);
        let mut command_buffer = gpu.command_buffer().expect("a command buffer");
        let mut encoder = begin(&mut command_buffer, &pass).expect("a render encoder");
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
        let Some(texture) = gpu.texture(PixelFormat::Bgra8Unorm, WIDTH, HEIGHT) else {
            return;
        };
        let pass = clear_pass(&texture);
        let mut command_buffer = gpu.command_buffer().expect("a command buffer");
        let mut encoder = begin(&mut command_buffer, &pass).expect("a render encoder");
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
    fn zero_counts_issue_nothing() {
        let Some(gpu) = TestGpu::new() else {
            return;
        };
        let Some(texture) = gpu.texture(PixelFormat::Bgra8Unorm, WIDTH, HEIGHT) else {
            return;
        };
        let pass = clear_pass(&texture);
        let mut command_buffer = gpu.command_buffer().expect("a command buffer");
        let mut encoder = begin(&mut command_buffer, &pass).expect("a render encoder");
        encoder
            .draw_primitives(PrimitiveType::Triangle, 0, 0, 1, 0)
            .expect("zero vertices is a no-op without a pipeline");
        assert_eq!(encoder.end().draws, 0);
    }
}
