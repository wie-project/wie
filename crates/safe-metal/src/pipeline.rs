//! Render pipeline states.

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_metal::MTLRenderPipelineState;

use crate::texture::PixelFormat;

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

/// A compiled render pipeline, with the metadata draw validation needs.
pub struct RenderPipelineState {
    pub(crate) raw: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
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

impl RenderPipelineState {
    /// The underlying Metal object, for sibling modules.
    pub(crate) fn raw(&self) -> &ProtocolObject<dyn MTLRenderPipelineState> {
        &self.raw
    }
}
