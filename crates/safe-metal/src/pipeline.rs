//! Render pipeline states.

use std::sync::Arc;

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::{
    MTLBlendFactor, MTLBlendOperation, MTLColorWriteMask, MTLDevice, MTLPrimitiveTopologyClass,
    MTLRenderPipelineDescriptor, MTLRenderPipelineState, MTLVertexDescriptor, MTLVertexFormat,
    MTLVertexStepFunction,
};

use crate::device::Device;
use crate::error::{Error, Result};
use crate::library::{Function, FunctionKind};
use crate::texture::PixelFormat;

/// Most vertex buffers (and attributes) Metal addresses from a vertex
/// descriptor: indices run `0..31`.
pub const MAX_VERTEX_BUFFERS: u64 = 31;

/// Colour attachments a render pipeline may write: indices run `0..8`.
pub const MAX_COLOR_ATTACHMENTS: usize = 8;

/// What the render encoder needs to know about one vertex-buffer slot of a
/// pipeline to bounds-check a draw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct VertexFetch {
    /// Metal buffer argument index.
    pub(crate) buffer_index: u64,
    /// Bytes between consecutive elements.
    pub(crate) stride: u64,
    /// Advances per instance rather than per vertex.
    pub(crate) per_instance: bool,
    /// One past the last byte any attribute reads within one element
    /// (`max(attribute.offset + attribute.size)`); a fetch of element `n`
    /// touches `n * stride .. n * stride + fetch_end`.
    pub(crate) fetch_end: u64,
}

/// The immutable metadata draw validation needs from a render pipeline.
///
/// Kept behind an [`Arc`] so an encoder can hold what it validates against
/// without borrowing the pipeline: a renderer that creates pipelines lazily
/// into a cache, mid-pass, must stay free to mutate that cache. The refcount
/// clone costs one atomic increment per pipeline switch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PipelineInfo {
    /// Vertex-buffer slots the pipeline's vertex descriptor fetches from.
    pub(crate) vertex_fetches: Vec<VertexFetch>,
    /// Colour attachment formats, index = attachment index.
    pub(crate) color_formats: Vec<Option<PixelFormat>>,
    /// Depth attachment format, if any.
    pub(crate) depth_format: Option<PixelFormat>,
    /// Stencil attachment format, if any.
    pub(crate) stencil_format: Option<PixelFormat>,
    /// MSAA sample count.
    pub(crate) sample_count: u32,
}

/// A compiled render pipeline, with the metadata draw validation needs.
pub struct RenderPipelineState {
    pub(crate) raw: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    info: Arc<PipelineInfo>,
}

impl RenderPipelineState {
    /// The underlying Metal object, for sibling modules.
    pub(crate) fn raw(&self) -> &ProtocolObject<dyn MTLRenderPipelineState> {
        &self.raw
    }

    /// The validation metadata an encoder clones when it binds this pipeline.
    pub(crate) fn info(&self) -> &Arc<PipelineInfo> {
        &self.info
    }

    /// Compile `descriptor` on `device`.
    ///
    /// The descriptor is validated here, not by Metal: wrong function kinds,
    /// a depth format in a colour slot and out-of-range vertex layouts are
    /// reported before any GPU object is created.
    pub fn new(device: &Device, descriptor: &RenderPipelineDescriptor) -> Result<Self> {
        descriptor.validate()?;
        let mtl = descriptor.to_mtl();
        let raw = device
            .raw()
            .newRenderPipelineStateWithDescriptor_error(&mtl)
            .map_err(|error| Error::Pipeline(error.localizedDescription().to_string()))?;
        Ok(Self {
            raw,
            info: Arc::new(PipelineInfo {
                vertex_fetches: descriptor.vertex_fetches(),
                color_formats: descriptor.color_formats(),
                depth_format: descriptor.depth_format,
                stencil_format: descriptor.stencil_format,
                sample_count: descriptor.sample_count,
            }),
        })
    }

    /// The MSAA sample count the pipeline was built with.
    pub fn sample_count(&self) -> u32 {
        self.info.sample_count
    }
}

impl std::fmt::Debug for RenderPipelineState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RenderPipelineState")
            .field("color_formats", &self.info.color_formats)
            .field("depth_format", &self.info.depth_format)
            .field("stencil_format", &self.info.stencil_format)
            .field("sample_count", &self.info.sample_count)
            .field("vertex_fetches", &self.info.vertex_fetches)
            .finish_non_exhaustive()
    }
}

/// One vertex attribute: how many bytes to read from a buffer element, at what
/// offset, and which buffer it comes from.
///
/// The attribute index Metal sees is the position of the attribute in
/// [`VertexDescriptor`]'s list, so declare attributes in the order the shader
/// writes them (`[[attribute(0)]]`, `[[attribute(1)]]`, …).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VertexAttribute {
    /// Component type and count.
    pub format: VertexFormat,
    /// Byte offset within one buffer element.
    pub offset: u64,
    /// Which vertex buffer the element lives in.
    pub buffer_index: u64,
}

impl VertexAttribute {
    /// A `format` attribute at `offset` bytes into buffer `buffer_index`.
    pub fn new(format: VertexFormat, offset: u64, buffer_index: u64) -> Self {
        Self {
            format,
            offset,
            buffer_index,
        }
    }
}

/// How often a vertex buffer advances between fetches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum VertexStep {
    /// One element per vertex.
    Vertex,
    /// One element per `step_rate` instances.
    Instance {
        /// Instances between elements; at least 1.
        step_rate: u64,
    },
    /// The same element for every draw.
    Constant,
}

/// One vertex buffer slot: how far apart its elements are and how it advances.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VertexBufferLayout {
    /// Metal buffer argument index.
    pub buffer_index: u64,
    /// Bytes between consecutive elements.
    pub stride: u64,
    /// How the slot advances.
    pub step: VertexStep,
}

impl VertexBufferLayout {
    /// A per-vertex layout with `stride` bytes between vertices.
    pub fn new(buffer_index: u64, stride: u64) -> Self {
        Self {
            buffer_index,
            stride,
            step: VertexStep::Vertex,
        }
    }

    /// A per-instance layout advancing every `step_rate` instances.
    pub fn per_instance(buffer_index: u64, stride: u64, step_rate: u64) -> Self {
        Self {
            buffer_index,
            stride,
            step: VertexStep::Instance { step_rate },
        }
    }

    /// A constant layout: one element shared by every draw.
    pub fn constant(buffer_index: u64, stride: u64) -> Self {
        Self {
            buffer_index,
            stride,
            step: VertexStep::Constant,
        }
    }
}

/// How a vertex buffer element is decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum VertexFormat {
    /// One `f32`.
    Float1,
    /// Two `f32`.
    Float2,
    /// Three `f32`.
    Float3,
    /// Four `f32`.
    Float4,
    /// Four `u8` mapped to `0.0..=1.0`.
    UChar4Normalized,
    /// Four `u8` in B, G, R, A order, mapped to `0.0..=1.0`: the byte layout of
    /// a D3DCOLOR, so `0xAARRGGBB` decodes to the colour that packed value
    /// names.
    UChar4NormalizedBgra,
    /// Two `i16`.
    Short2,
    /// Four `i16`.
    Short4,
    /// Two `i16` mapped to `-1.0..=1.0`.
    Short2Normalized,
    /// Four `i16` mapped to `-1.0..=1.0`.
    Short4Normalized,
    /// Two `f16`.
    Half2,
    /// Four `f16`.
    Half4,
    /// One `u32`.
    UInt1,
}

impl VertexFormat {
    /// Bytes one attribute of this format occupies.
    pub fn size(self) -> u64 {
        match self {
            Self::Float1 | Self::UInt1 => 4,
            Self::Float2 => 8,
            Self::Float3 => 12,
            Self::Float4 => 16,
            Self::UChar4Normalized | Self::UChar4NormalizedBgra | Self::Short2 => 4,
            Self::Short4 | Self::Short4Normalized | Self::Half4 => 8,
            Self::Short2Normalized | Self::Half2 => 4,
        }
    }

    /// The matching Metal vertex format.
    pub(crate) fn to_mtl(self) -> MTLVertexFormat {
        match self {
            Self::Float1 => MTLVertexFormat::Float,
            Self::Float2 => MTLVertexFormat::Float2,
            Self::Float3 => MTLVertexFormat::Float3,
            Self::Float4 => MTLVertexFormat::Float4,
            Self::UChar4Normalized => MTLVertexFormat::UChar4Normalized,
            Self::UChar4NormalizedBgra => MTLVertexFormat::UChar4Normalized_BGRA,
            Self::Short2 => MTLVertexFormat::Short2,
            Self::Short4 => MTLVertexFormat::Short4,
            Self::Short2Normalized => MTLVertexFormat::Short2Normalized,
            Self::Short4Normalized => MTLVertexFormat::Short4Normalized,
            Self::Half2 => MTLVertexFormat::Half2,
            Self::Half4 => MTLVertexFormat::Half4,
            Self::UInt1 => MTLVertexFormat::UInt,
        }
    }
}

/// Which vertex buffer slots a draw binds, and how the shader reads them.
///
/// Layouts must exist for every buffer an attribute names, and layouts without
/// attributes may be omitted: only referenced slots end up in the pipeline's
/// fetch metadata.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VertexDescriptor {
    attributes: Vec<VertexAttribute>,
    layouts: Vec<VertexBufferLayout>,
}

impl VertexDescriptor {
    /// An empty descriptor: no attributes, no layouts.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add an attribute. Its Metal attribute index is its position here.
    pub fn with_attribute(mut self, attribute: VertexAttribute) -> Self {
        self.attributes.push(attribute);
        self
    }

    /// Add a buffer layout.
    pub fn with_layout(mut self, layout: VertexBufferLayout) -> Self {
        self.layouts.push(layout);
        self
    }

    /// The attributes, in Metal attribute-index order.
    pub fn attributes(&self) -> &[VertexAttribute] {
        &self.attributes
    }

    /// The buffer layouts.
    pub fn layouts(&self) -> &[VertexBufferLayout] {
        &self.layouts
    }

    /// Check everything Metal would otherwise trust.
    ///
    /// Rejects indices at or past 31, duplicate slots, strides that are not a
    /// multiple of 4, a zero step rate, an attribute that reaches past its
    /// layout's stride, and an attribute whose buffer has no layout.
    pub fn validate(&self) -> Result<()> {
        if self.attributes.len() > MAX_VERTEX_BUFFERS as usize {
            return Err(Error::InvalidArgument("more than 31 vertex attributes"));
        }
        if self.layouts.len() > MAX_VERTEX_BUFFERS as usize {
            return Err(Error::InvalidArgument("more than 31 vertex buffer layouts"));
        }

        for (index, layout) in self.layouts.iter().enumerate() {
            if layout.buffer_index >= MAX_VERTEX_BUFFERS {
                return Err(Error::InvalidArgument("vertex buffer index out of range"));
            }
            if self.layouts[..index]
                .iter()
                .any(|other| other.buffer_index == layout.buffer_index)
            {
                return Err(Error::InvalidArgument("duplicate vertex buffer index"));
            }
            if layout.stride % 4 != 0 {
                return Err(Error::InvalidArgument(
                    "vertex buffer stride must be a multiple of 4",
                ));
            }
            if let VertexStep::Instance { step_rate: 0 } = layout.step {
                return Err(Error::InvalidArgument(
                    "per-instance step rate must be at least 1",
                ));
            }
        }

        for attribute in &self.attributes {
            if attribute.buffer_index >= MAX_VERTEX_BUFFERS {
                return Err(Error::InvalidArgument("vertex buffer index out of range"));
            }
            if attribute.offset % 4 != 0 {
                return Err(Error::InvalidArgument(
                    "vertex attribute offset must be a multiple of 4",
                ));
            }
            let Some(layout) = self
                .layouts
                .iter()
                .find(|layout| layout.buffer_index == attribute.buffer_index)
            else {
                return Err(Error::MissingBinding("vertex buffer layout"));
            };
            // A constant slot ignores the stride, so the attribute need not fit.
            if layout.step == VertexStep::Constant {
                continue;
            }
            if layout.stride == 0 {
                return Err(Error::InvalidArgument(
                    "attribute references a vertex layout with zero stride",
                ));
            }
            crate::error::check_range(
                "vertex attribute",
                attribute.offset,
                attribute.format.size(),
                layout.stride,
            )?;
        }

        Ok(())
    }

    /// The buffer slots the pipeline fetches from, one entry per referenced
    /// layout.
    ///
    /// Only valid after [`Self::validate`], which bounds every
    /// `offset + size` by the layout's stride.
    fn fetches(&self) -> Vec<VertexFetch> {
        let mut fetches: Vec<VertexFetch> = self
            .layouts
            .iter()
            .filter_map(|layout| {
                let fetch_end = self
                    .attributes
                    .iter()
                    .filter(|attribute| attribute.buffer_index == layout.buffer_index)
                    .map(|attribute| attribute.offset.saturating_add(attribute.format.size()))
                    .max()?;
                Some(VertexFetch {
                    buffer_index: layout.buffer_index,
                    stride: layout.stride,
                    per_instance: matches!(layout.step, VertexStep::Instance { .. }),
                    fetch_end,
                })
            })
            .collect();
        fetches.sort_by_key(|fetch| fetch.buffer_index);
        fetches
    }

    /// Build the Metal descriptor.
    ///
    /// Caller must have called [`Self::validate`]: the attribute indices used
    /// here are below Metal's array length only because validation checked it.
    #[expect(
        unsafe_code,
        reason = "MTLVertexDescriptor's indexed accessors and integer setters are unsafe in objc2"
    )]
    fn to_mtl(&self) -> Retained<MTLVertexDescriptor> {
        let descriptor = MTLVertexDescriptor::vertexDescriptor();
        let attributes = descriptor.attributes();
        let layouts = descriptor.layouts();
        for (index, attribute) in self.attributes.iter().enumerate() {
            // SAFETY: Metal's attribute array holds 31 slots and `validate`
            // rejected more attributes than that, so `index` is in range.
            let mtl_attribute = unsafe { attributes.objectAtIndexedSubscript(index) };
            mtl_attribute.setFormat(attribute.format.to_mtl());
            // SAFETY: the offset and buffer index were range-checked against
            // the layout stride and Metal's buffer count in `validate`.
            unsafe {
                mtl_attribute.setOffset(attribute.offset as usize);
                mtl_attribute.setBufferIndex(attribute.buffer_index as usize);
            }
        }
        for layout in &self.layouts {
            let index = layout.buffer_index as usize;
            // SAFETY: Metal's layout array holds 31 slots, and `validate`
            // rejected any buffer index at or past 31.
            let mtl_layout = unsafe { layouts.objectAtIndexedSubscript(index) };
            let (step_function, step_rate) = match layout.step {
                VertexStep::Vertex => (MTLVertexStepFunction::PerVertex, 1),
                VertexStep::Instance { step_rate } => {
                    (MTLVertexStepFunction::PerInstance, step_rate)
                }
                VertexStep::Constant => (MTLVertexStepFunction::Constant, 1),
            };
            mtl_layout.setStepFunction(step_function);
            // SAFETY: both integers were validated (stride a multiple of 4, step
            // rate at least 1) and fit the `usize` Metal takes.
            unsafe {
                mtl_layout.setStride(layout.stride as usize);
                mtl_layout.setStepRate(step_rate as usize);
            }
        }
        descriptor
    }
}

/// One source or destination term in the blend equation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum BlendFactor {
    /// `0`.
    Zero,
    /// `1`.
    One,
    /// Source colour.
    SourceColor,
    /// `1 - source colour`.
    OneMinusSourceColor,
    /// Source alpha.
    SourceAlpha,
    /// `1 - source alpha`.
    OneMinusSourceAlpha,
    /// Destination colour.
    DestinationColor,
    /// `1 - destination colour`.
    OneMinusDestinationColor,
    /// Destination alpha.
    DestinationAlpha,
    /// `1 - destination alpha`.
    OneMinusDestinationAlpha,
    /// `min(source alpha, 1 - destination alpha)`.
    SourceAlphaSaturated,
    /// The blend constant's colour; set per draw by the encoder.
    ConstantColor,
    /// `1 -` the blend constant's colour.
    OneMinusConstantColor,
    /// The blend constant's alpha.
    ConstantAlpha,
    /// `1 -` the blend constant's alpha.
    OneMinusConstantAlpha,
    /// Secondary source colour.
    Source1Color,
    /// `1 -` secondary source colour.
    OneMinusSource1Color,
    /// Secondary source alpha.
    Source1Alpha,
    /// `1 -` secondary source alpha.
    OneMinusSource1Alpha,
}

impl BlendFactor {
    /// The matching Metal blend factor.
    pub(crate) fn to_mtl(self) -> MTLBlendFactor {
        match self {
            Self::Zero => MTLBlendFactor::Zero,
            Self::One => MTLBlendFactor::One,
            Self::SourceColor => MTLBlendFactor::SourceColor,
            Self::OneMinusSourceColor => MTLBlendFactor::OneMinusSourceColor,
            Self::SourceAlpha => MTLBlendFactor::SourceAlpha,
            Self::OneMinusSourceAlpha => MTLBlendFactor::OneMinusSourceAlpha,
            Self::DestinationColor => MTLBlendFactor::DestinationColor,
            Self::OneMinusDestinationColor => MTLBlendFactor::OneMinusDestinationColor,
            Self::DestinationAlpha => MTLBlendFactor::DestinationAlpha,
            Self::OneMinusDestinationAlpha => MTLBlendFactor::OneMinusDestinationAlpha,
            Self::SourceAlphaSaturated => MTLBlendFactor::SourceAlphaSaturated,
            Self::ConstantColor => MTLBlendFactor::BlendColor,
            Self::OneMinusConstantColor => MTLBlendFactor::OneMinusBlendColor,
            Self::ConstantAlpha => MTLBlendFactor::BlendAlpha,
            Self::OneMinusConstantAlpha => MTLBlendFactor::OneMinusBlendAlpha,
            Self::Source1Color => MTLBlendFactor::Source1Color,
            Self::OneMinusSource1Color => MTLBlendFactor::OneMinusSource1Color,
            Self::Source1Alpha => MTLBlendFactor::Source1Alpha,
            Self::OneMinusSource1Alpha => MTLBlendFactor::OneMinusSource1Alpha,
        }
    }
}

/// How the two blended terms combine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum BlendOperation {
    /// `source * src + destination * dst`.
    Add,
    /// `source * src - destination * dst`.
    Subtract,
    /// `destination * dst - source * src`.
    ReverseSubtract,
    /// `min(source * src, destination * dst)`.
    Min,
    /// `max(source * src, destination * dst)`.
    Max,
}

impl BlendOperation {
    /// The matching Metal blend operation.
    pub(crate) fn to_mtl(self) -> MTLBlendOperation {
        match self {
            Self::Add => MTLBlendOperation::Add,
            Self::Subtract => MTLBlendOperation::Subtract,
            Self::ReverseSubtract => MTLBlendOperation::ReverseSubtract,
            Self::Min => MTLBlendOperation::Min,
            Self::Max => MTLBlendOperation::Max,
        }
    }
}

/// How one colour attachment blends a fragment against what it already holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlendState {
    /// Source factor for the colour channels.
    pub src_rgb: BlendFactor,
    /// Destination factor for the colour channels.
    pub dst_rgb: BlendFactor,
    /// How the colour channels combine.
    pub rgb_op: BlendOperation,
    /// Source factor for the alpha channel.
    pub src_alpha: BlendFactor,
    /// Destination factor for the alpha channel.
    pub dst_alpha: BlendFactor,
    /// How the alpha channel combines.
    pub alpha_op: BlendOperation,
}

impl BlendState {
    /// Straight alpha blending: `src * srcAlpha + dst * (1 - srcAlpha)`.
    pub fn alpha() -> Self {
        Self {
            src_rgb: BlendFactor::SourceAlpha,
            dst_rgb: BlendFactor::OneMinusSourceAlpha,
            rgb_op: BlendOperation::Add,
            src_alpha: BlendFactor::One,
            dst_alpha: BlendFactor::OneMinusSourceAlpha,
            alpha_op: BlendOperation::Add,
        }
    }

    /// Additive blending: `src + dst`, alpha accumulated the same way.
    pub fn additive() -> Self {
        Self {
            src_rgb: BlendFactor::One,
            dst_rgb: BlendFactor::One,
            rgb_op: BlendOperation::Add,
            src_alpha: BlendFactor::One,
            dst_alpha: BlendFactor::One,
            alpha_op: BlendOperation::Add,
        }
    }
}

/// Which of a colour attachment's channels a fragment may write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColorWriteMask(u8);

impl ColorWriteMask {
    /// Write nothing.
    pub const NONE: Self = Self(0);
    /// Write the red channel.
    pub const RED: Self = Self(0b0001);
    /// Write the green channel.
    pub const GREEN: Self = Self(0b0010);
    /// Write the blue channel.
    pub const BLUE: Self = Self(0b0100);
    /// Write the alpha channel.
    pub const ALPHA: Self = Self(0b1000);
    /// Write every channel.
    pub const ALL: Self = Self(0b1111);

    /// Whether every channel of `other` is written.
    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// The union of two masks.
    pub fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// The matching Metal write mask.
    pub(crate) fn to_mtl(self) -> MTLColorWriteMask {
        let mut bits = MTLColorWriteMask::None.0;
        if self.contains(Self::RED) {
            bits |= MTLColorWriteMask::Red.0;
        }
        if self.contains(Self::GREEN) {
            bits |= MTLColorWriteMask::Green.0;
        }
        if self.contains(Self::BLUE) {
            bits |= MTLColorWriteMask::Blue.0;
        }
        if self.contains(Self::ALPHA) {
            bits |= MTLColorWriteMask::Alpha.0;
        }
        MTLColorWriteMask(bits)
    }
}

impl Default for ColorWriteMask {
    /// Metal's default: every channel.
    fn default() -> Self {
        Self::ALL
    }
}

impl std::ops::BitOr for ColorWriteMask {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        self.union(rhs)
    }
}

/// What one colour attachment of a render pipeline is and how it blends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColorAttachment {
    /// The attachment's pixel format; must not be a depth format.
    pub format: PixelFormat,
    /// Blending to apply, or `None` to overwrite the attachment.
    pub blending: Option<BlendState>,
    /// Which channels the fragment shader may write.
    pub write_mask: ColorWriteMask,
}

impl ColorAttachment {
    /// An attachment that is overwritten, writing every channel.
    pub fn new(format: PixelFormat) -> Self {
        Self {
            format,
            blending: None,
            write_mask: ColorWriteMask::ALL,
        }
    }

    /// Blend the fragment into what the attachment already holds.
    pub fn with_blending(mut self, blending: BlendState) -> Self {
        self.blending = Some(blending);
        self
    }

    /// Restrict which channels are written.
    pub fn with_write_mask(mut self, write_mask: ColorWriteMask) -> Self {
        self.write_mask = write_mask;
        self
    }
}

/// The primitive a pipeline draws, which Metal needs to pick its vertex
/// shader's generated code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum PrimitiveTopology {
    /// Points.
    Point,
    /// Lines.
    Line,
    /// Triangles, the default.
    #[default]
    Triangle,
}

impl PrimitiveTopology {
    /// The matching Metal topology class.
    pub(crate) fn to_mtl(self) -> MTLPrimitiveTopologyClass {
        match self {
            Self::Point => MTLPrimitiveTopologyClass::Point,
            Self::Line => MTLPrimitiveTopologyClass::Line,
            Self::Triangle => MTLPrimitiveTopologyClass::Triangle,
        }
    }
}

/// Everything [`RenderPipelineState::new`] needs, built one term at a time.
pub struct RenderPipelineDescriptor {
    vertex_function: Function,
    fragment_function: Option<Function>,
    vertex_descriptor: Option<VertexDescriptor>,
    color_attachments: Vec<(usize, ColorAttachment)>,
    depth_format: Option<PixelFormat>,
    stencil_format: Option<PixelFormat>,
    sample_count: u32,
    alpha_to_coverage: bool,
    rasterization_enabled: bool,
    primitive_topology: PrimitiveTopology,
}

impl RenderPipelineDescriptor {
    /// A single-sample pipeline with no attachments yet.
    pub fn new(vertex_function: Function) -> Self {
        Self {
            vertex_function,
            fragment_function: None,
            vertex_descriptor: None,
            color_attachments: Vec::new(),
            depth_format: None,
            stencil_format: None,
            sample_count: 1,
            alpha_to_coverage: false,
            rasterization_enabled: true,
            primitive_topology: PrimitiveTopology::default(),
        }
    }

    /// The fragment shader that shades each covered sample.
    pub fn with_fragment_function(mut self, function: Function) -> Self {
        self.fragment_function = Some(function);
        self
    }

    /// The vertex layout the vertex shader reads its `[[stage_in]]` from.
    pub fn with_vertex_descriptor(mut self, descriptor: VertexDescriptor) -> Self {
        self.vertex_descriptor = Some(descriptor);
        self
    }

    /// The colour attachment at `index`, which must be below 8.
    pub fn with_color_attachment(mut self, index: usize, attachment: ColorAttachment) -> Self {
        self.color_attachments.push((index, attachment));
        self
    }

    /// The depth attachment's format, which must be a depth format.
    pub fn with_depth_format(mut self, format: PixelFormat) -> Self {
        self.depth_format = Some(format);
        self
    }

    /// The stencil attachment's format, which must carry a stencil aspect.
    pub fn with_stencil_format(mut self, format: PixelFormat) -> Self {
        self.stencil_format = Some(format);
        self
    }

    /// Samples per pixel: 1, 2 or 4.
    pub fn with_sample_count(mut self, sample_count: u32) -> Self {
        self.sample_count = sample_count;
        self
    }

    /// Turn the fragment's alpha into coverage instead of blending it.
    pub fn with_alpha_to_coverage(mut self, enabled: bool) -> Self {
        self.alpha_to_coverage = enabled;
        self
    }

    /// Whether rasterization happens at all; off is for shadow-less passes
    /// that only need the pipeline's metadata.
    pub fn with_rasterization(mut self, enabled: bool) -> Self {
        self.rasterization_enabled = enabled;
        self
    }

    /// The primitive the pipeline is built for.
    pub fn with_primitive_topology(mut self, topology: PrimitiveTopology) -> Self {
        self.primitive_topology = topology;
        self
    }

    /// The MSAA sample count this descriptor asks for.
    pub fn sample_count(&self) -> u32 {
        self.sample_count
    }

    /// Check everything Metal would otherwise trust.
    ///
    /// Rejects a vertex function that is not a vertex entry point, a fragment
    /// function that is not a fragment one, a colour attachment at or past 8 or
    /// holding a depth format, a mismatch between depth and stencil formats, an
    /// unsupported sample count, and an invalid vertex descriptor.
    pub fn validate(&self) -> Result<()> {
        if self.vertex_function.kind() != FunctionKind::Vertex {
            return Err(Error::InvalidArgument(
                "pipeline vertex function is not a vertex entry point",
            ));
        }
        if let Some(fragment) = &self.fragment_function
            && fragment.kind() != FunctionKind::Fragment
        {
            return Err(Error::InvalidArgument(
                "pipeline fragment function is not a fragment entry point",
            ));
        }

        if !matches!(self.sample_count, 1 | 2 | 4) {
            return Err(Error::InvalidArgument("sample count must be 1, 2 or 4"));
        }

        if let Some(format) = self.depth_format {
            if !format.is_depth() {
                return Err(Error::InvalidArgument(
                    "depth attachment format is not a depth format",
                ));
            }
            // A combined depth+stencil format is only valid when both slots are
            // set to it; Metal rejects a half-specified attachment.
            if format.has_stencil() != self.stencil_format.is_some() {
                return Err(Error::InvalidArgument(
                    "depth format with a stencil aspect needs a matching stencil format",
                ));
            }
        }
        if let Some(format) = self.stencil_format {
            if !format.has_stencil() {
                return Err(Error::InvalidArgument(
                    "stencil attachment format has no stencil aspect",
                ));
            }
            if self.depth_format != Some(format) {
                return Err(Error::InvalidArgument(
                    "stencil format must match the depth format",
                ));
            }
        }

        if self.color_attachments.is_empty() && self.depth_format.is_none() {
            return Err(Error::InvalidArgument(
                "pipeline needs a colour or depth attachment",
            ));
        }

        for (index, (attachment_index, attachment)) in self.color_attachments.iter().enumerate() {
            if *attachment_index >= MAX_COLOR_ATTACHMENTS {
                return Err(Error::InvalidArgument(
                    "colour attachment index out of range",
                ));
            }
            if attachment.format.is_depth() {
                return Err(Error::InvalidArgument(
                    "colour attachment format is a depth format",
                ));
            }
            if self.color_attachments[..index]
                .iter()
                .any(|(other, _)| other == attachment_index)
            {
                return Err(Error::InvalidArgument("duplicate colour attachment index"));
            }
        }

        if let Some(descriptor) = &self.vertex_descriptor {
            descriptor.validate()?;
        }

        Ok(())
    }

    /// Colour attachment formats by index, `None` where nothing is attached.
    fn color_formats(&self) -> Vec<Option<PixelFormat>> {
        let count = self
            .color_attachments
            .iter()
            .map(|(index, _)| index + 1)
            .max()
            .unwrap_or(0);
        let mut formats = vec![None; count];
        for (index, attachment) in &self.color_attachments {
            formats[*index] = Some(attachment.format);
        }
        formats
    }

    /// The per-buffer fetch metadata a draw needs, from the vertex descriptor.
    fn vertex_fetches(&self) -> Vec<VertexFetch> {
        self.vertex_descriptor
            .as_ref()
            .map(VertexDescriptor::fetches)
            .unwrap_or_default()
    }

    /// Build the Metal descriptor.
    ///
    /// Caller must have called [`Self::validate`].
    #[expect(
        unsafe_code,
        reason = "MTLRenderPipelineDescriptor's colour-attachment array accessor and \
                  setInputPrimitiveTopology: are unsafe in objc2"
    )]
    fn to_mtl(&self) -> Retained<MTLRenderPipelineDescriptor> {
        let descriptor = MTLRenderPipelineDescriptor::new();
        descriptor.setVertexFunction(Some(self.vertex_function.raw()));
        descriptor.setFragmentFunction(self.fragment_function.as_ref().map(Function::raw));
        if let Some(vertex_descriptor) = &self.vertex_descriptor {
            descriptor.setVertexDescriptor(Some(&vertex_descriptor.to_mtl()));
        }
        descriptor.setRasterSampleCount(self.sample_count as usize);
        descriptor.setAlphaToCoverageEnabled(self.alpha_to_coverage);
        descriptor.setRasterizationEnabled(self.rasterization_enabled);
        if let Some(format) = self.depth_format {
            descriptor.setDepthAttachmentPixelFormat(format.to_mtl());
        }
        if let Some(format) = self.stencil_format {
            descriptor.setStencilAttachmentPixelFormat(format.to_mtl());
        }
        // SAFETY: Metal's topology classes are the three this enum maps, all of
        // which are valid for a render pipeline.
        unsafe { descriptor.setInputPrimitiveTopology(self.primitive_topology.to_mtl()) };

        let attachments = descriptor.colorAttachments();
        for (index, attachment) in &self.color_attachments {
            // SAFETY: `validate` rejected any index at or past 8, and Metal's
            // attachment array has exactly 8 slots.
            let mtl_attachment = unsafe { attachments.objectAtIndexedSubscript(*index) };
            mtl_attachment.setPixelFormat(attachment.format.to_mtl());
            mtl_attachment.setWriteMask(attachment.write_mask.to_mtl());
            if let Some(blending) = attachment.blending {
                mtl_attachment.setBlendingEnabled(true);
                mtl_attachment.setSourceRGBBlendFactor(blending.src_rgb.to_mtl());
                mtl_attachment.setDestinationRGBBlendFactor(blending.dst_rgb.to_mtl());
                mtl_attachment.setRgbBlendOperation(blending.rgb_op.to_mtl());
                mtl_attachment.setSourceAlphaBlendFactor(blending.src_alpha.to_mtl());
                mtl_attachment.setDestinationAlphaBlendFactor(blending.dst_alpha.to_mtl());
                mtl_attachment.setAlphaBlendOperation(blending.alpha_op.to_mtl());
            }
        }

        descriptor
    }
}

impl std::fmt::Debug for RenderPipelineDescriptor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RenderPipelineDescriptor")
            .field("vertex_function", &self.vertex_function)
            .field("fragment_function", &self.fragment_function)
            .field("vertex_descriptor", &self.vertex_descriptor)
            .field("color_attachments", &self.color_attachments)
            .field("depth_format", &self.depth_format)
            .field("stencil_format", &self.stencil_format)
            .field("sample_count", &self.sample_count)
            .field("alpha_to_coverage", &self.alpha_to_coverage)
            .field("rasterization_enabled", &self.rasterization_enabled)
            .field("primitive_topology", &self.primitive_topology)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::{CompileOptions, Library};

    const SOURCE: &str = r#"
#include <metal_stdlib>
using namespace metal;

struct VertexIn {
    float4 position [[attribute(0)]];
    float4 color [[attribute(1)]];
    half2 texcoord [[attribute(2)]];
};

struct VertexOut {
    float4 position [[position]];
    float4 color;
    float2 uv;
};

vertex VertexOut vertex_entry(VertexIn in [[stage_in]]) {
    VertexOut out;
    out.position = in.position;
    out.color = in.color;
    out.uv = float2(in.texcoord);
    return out;
}

vertex VertexOut simple_vertex(uint id [[vertex_id]]) {
    VertexOut out;
    out.position = float4(float(id), 0.0, 0.0, 1.0);
    out.color = float4(1.0);
    out.uv = float2(0.0);
    return out;
}

fragment float4 fragment_entry(VertexOut in [[stage_in]]) {
    return in.color;
}

fragment float4 flat_fragment() {
    return float4(1.0);
}
"#;

    fn device() -> Option<Device> {
        Device::system_default().ok()
    }

    fn library() -> Option<Library> {
        let device = device()?;
        Some(Library::from_source(&device, SOURCE, &CompileOptions::default()).expect("valid MSL"))
    }

    /// Two per-vertex `float4`s and one per-instance `short2`.
    fn descriptor_with_instances() -> VertexDescriptor {
        VertexDescriptor::new()
            .with_layout(VertexBufferLayout::new(0, 32))
            .with_layout(VertexBufferLayout::per_instance(2, 16, 1))
            .with_attribute(VertexAttribute::new(VertexFormat::Float4, 0, 0))
            .with_attribute(VertexAttribute::new(VertexFormat::Float4, 16, 0))
            .with_attribute(VertexAttribute::new(VertexFormat::Short2Normalized, 0, 2))
    }

    #[test]
    fn vertex_descriptor_rejects_attribute_past_stride() {
        let descriptor = VertexDescriptor::new()
            .with_layout(VertexBufferLayout::new(0, 16))
            .with_attribute(VertexAttribute::new(VertexFormat::Float4, 4, 0));
        assert_eq!(
            descriptor.validate(),
            Err(Error::OutOfBounds {
                what: "vertex attribute",
                start: 4,
                len: 16,
                limit: 16,
            })
        );
    }

    #[test]
    fn vertex_descriptor_rejects_unaligned_stride_and_bad_indices() {
        let unaligned_stride = VertexDescriptor::new()
            .with_layout(VertexBufferLayout::new(0, 18))
            .with_attribute(VertexAttribute::new(VertexFormat::Half2, 0, 0));
        assert_eq!(
            unaligned_stride.validate(),
            Err(Error::InvalidArgument(
                "vertex buffer stride must be a multiple of 4"
            ))
        );

        let buffer_31 = VertexDescriptor::new()
            .with_layout(VertexBufferLayout::new(31, 16))
            .with_attribute(VertexAttribute::new(VertexFormat::Float4, 0, 31));
        assert_eq!(
            buffer_31.validate(),
            Err(Error::InvalidArgument("vertex buffer index out of range"))
        );

        let unaligned_offset = VertexDescriptor::new()
            .with_layout(VertexBufferLayout::new(0, 16))
            .with_attribute(VertexAttribute::new(VertexFormat::Float2, 2, 0));
        assert_eq!(
            unaligned_offset.validate(),
            Err(Error::InvalidArgument(
                "vertex attribute offset must be a multiple of 4"
            ))
        );

        let undefined_layout = VertexDescriptor::new()
            .with_layout(VertexBufferLayout::new(0, 16))
            .with_attribute(VertexAttribute::new(VertexFormat::Float4, 0, 1));
        assert_eq!(
            undefined_layout.validate(),
            Err(Error::MissingBinding("vertex buffer layout"))
        );

        assert_eq!(descriptor_with_instances().validate(), Ok(()));
    }

    #[test]
    fn pipeline_with_vertex_descriptor_and_blending() {
        let Some(library) = library() else {
            return;
        };
        let Some(device) = device() else {
            return;
        };
        let descriptor = RenderPipelineDescriptor::new(
            library
                .function("vertex_entry")
                .expect("vertex entry point"),
        )
        .with_fragment_function(
            library
                .function("fragment_entry")
                .expect("fragment entry point"),
        )
        .with_vertex_descriptor(descriptor_with_instances())
        .with_color_attachment(
            0,
            ColorAttachment::new(PixelFormat::Bgra8Unorm)
                .with_blending(BlendState::alpha())
                .with_write_mask(ColorWriteMask::ALL),
        );
        assert_eq!(descriptor.validate(), Ok(()));

        let pipeline = RenderPipelineState::new(&device, &descriptor).expect("pipeline builds");

        assert_eq!(
            pipeline.info().color_formats,
            vec![Some(PixelFormat::Bgra8Unorm)]
        );
        assert_eq!(pipeline.info().depth_format, None);
        assert_eq!(pipeline.info().stencil_format, None);
        assert_eq!(pipeline.sample_count(), 1);
        assert_eq!(
            pipeline.info().vertex_fetches,
            vec![
                VertexFetch {
                    buffer_index: 0,
                    stride: 32,
                    per_instance: false,
                    fetch_end: 32,
                },
                VertexFetch {
                    buffer_index: 2,
                    stride: 16,
                    per_instance: true,
                    fetch_end: 4,
                },
            ]
        );
    }

    #[test]
    fn pipeline_with_depth_only_attachment() {
        let Some(library) = library() else {
            return;
        };
        let Some(device) = device() else {
            return;
        };
        let descriptor =
            RenderPipelineDescriptor::new(library.function("simple_vertex").expect("vertex"))
                .with_fragment_function(library.function("flat_fragment").expect("fragment"))
                .with_depth_format(PixelFormat::Depth32Float);
        let pipeline = RenderPipelineState::new(&device, &descriptor).expect("depth-only pipeline");
        assert_eq!(
            pipeline.info().depth_format,
            Some(PixelFormat::Depth32Float)
        );
        assert!(pipeline.info().color_formats.is_empty());
    }

    #[test]
    fn pipeline_rejects_depth_format_in_colour_slot() {
        let Some(library) = library() else {
            return;
        };
        let descriptor =
            RenderPipelineDescriptor::new(library.function("vertex_entry").expect("vertex"))
                .with_color_attachment(0, ColorAttachment::new(PixelFormat::Depth32Float));
        assert_eq!(
            descriptor.validate(),
            Err(Error::InvalidArgument(
                "colour attachment format is a depth format"
            ))
        );

        let attachment_8 =
            RenderPipelineDescriptor::new(library.function("vertex_entry").expect("vertex"))
                .with_color_attachment(8, ColorAttachment::new(PixelFormat::Bgra8Unorm));
        assert_eq!(
            attachment_8.validate(),
            Err(Error::InvalidArgument(
                "colour attachment index out of range"
            ))
        );

        let bad_sample_count =
            RenderPipelineDescriptor::new(library.function("vertex_entry").expect("vertex"))
                .with_color_attachment(0, ColorAttachment::new(PixelFormat::Bgra8Unorm))
                .with_sample_count(3);
        assert_eq!(
            bad_sample_count.validate(),
            Err(Error::InvalidArgument("sample count must be 1, 2 or 4"))
        );

        let no_attachments =
            RenderPipelineDescriptor::new(library.function("vertex_entry").expect("vertex"));
        assert_eq!(
            no_attachments.validate(),
            Err(Error::InvalidArgument(
                "pipeline needs a colour or depth attachment"
            ))
        );
    }

    #[test]
    fn pipeline_rejects_wrong_function_kinds() {
        let Some(library) = library() else {
            return;
        };
        let fragment_only = RenderPipelineDescriptor::new(
            library
                .function("fragment_entry")
                .expect("fragment entry point"),
        )
        .with_color_attachment(0, ColorAttachment::new(PixelFormat::Bgra8Unorm));
        assert_eq!(
            fragment_only.validate(),
            Err(Error::InvalidArgument(
                "pipeline vertex function is not a vertex entry point"
            ))
        );

        let swapped_fragment =
            RenderPipelineDescriptor::new(library.function("vertex_entry").expect("vertex"))
                .with_fragment_function(library.function("vertex_entry").expect("vertex"))
                .with_color_attachment(0, ColorAttachment::new(PixelFormat::Bgra8Unorm));
        assert_eq!(
            swapped_fragment.validate(),
            Err(Error::InvalidArgument(
                "pipeline fragment function is not a fragment entry point"
            ))
        );
    }

    #[test]
    fn pipeline_rejects_invalid_vertex_descriptor() {
        let Some(library) = library() else {
            return;
        };
        let descriptor =
            RenderPipelineDescriptor::new(library.function("vertex_entry").expect("vertex"))
                .with_vertex_descriptor(
                    VertexDescriptor::new()
                        .with_layout(VertexBufferLayout::new(0, 16))
                        .with_attribute(VertexAttribute::new(VertexFormat::Float4, 8, 0)),
                )
                .with_color_attachment(0, ColorAttachment::new(PixelFormat::Bgra8Unorm));
        assert!(matches!(
            descriptor.validate(),
            Err(Error::OutOfBounds { .. })
        ));
    }

    #[test]
    fn pipeline_state_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<RenderPipelineState>();
        assert_send_sync::<RenderPipelineDescriptor>();
    }
}
