//! The D3D11 → Metal enumerations the replay needs, in one place.
//!
//! Every function here is a total mapping from a documented D3D11 constant to
//! the `safe-metal` enum that means the same thing. They live in their own
//! module because both the pipeline-builder half of the replay
//! ([`super::render`]) and the encoder half ([`super::encode`]) need them, and a
//! third copy of "what is `D3D11_BLEND_SRC_ALPHA`" is how two paths drift.
//!
//! A value WIE does not model resolves to the *neutral* member of its family
//! rather than an error: a blend factor of `One`, a compare of `Always`, a fill
//! of `Fill`. That is deliberate — a D3D11 device with no state object bound
//! draws with these exact defaults, so the neutral mapping is the D3D11 answer,
//! not a guess.

use safe_metal::depth_stencil::CompareFunction;
use safe_metal::library::Function;
use safe_metal::pipeline::{
    BlendFactor, BlendOperation, BlendState, ColorAttachment, ColorWriteMask, PrimitiveTopology,
    RenderPipelineDescriptor, VertexFormat,
};
use safe_metal::render::{FillMode, IndexType};
use safe_metal::sampler::{
    AddressMode, CompareFunction as SamplerCompare, Filter, MipFilter, SamplerDescriptor,
};
use safe_metal::texture::{PixelFormat, TextureUsage};

use super::encode::PipelineKey;
use super::state::{BlendDesc, RasterizerDesc, SamplerDesc};

/// Format `DXGI_FORMAT_B8G8R8A8_UNORM`: the format a swap chain target always
/// has, whatever format the guest created its view with.
pub(crate) const DXGI_B8G8R8A8_UNORM: u32 = 87;

/// Format `DXGI_FORMAT_R16_UINT`.
pub(crate) const DXGI_R16_UINT: u32 = 57;

/// The Metal pixel format for a `DXGI_FORMAT`, or `None` when WIE has no
/// counterpart (a compressed or packed format it never creates a texture for).
pub(crate) fn pixel_format(format: u32) -> Option<PixelFormat> {
    Some(match format {
        // R32G32B32A32_FLOAT.
        2 => PixelFormat::Rgba32Float,
        // R16G16B16A16_FLOAT.
        10 => PixelFormat::Rgba16Float,
        // D32_FLOAT_S8X24_UINT and D24_UNORM_S8_UINT.
        19 | 44 => PixelFormat::Depth32FloatStencil8,
        // R10G10B10A2_TYPELESS / _UNORM.
        23 | 22 => PixelFormat::Rgb10a2Unorm,
        // R11G11B10_FLOAT.
        25 => PixelFormat::Rg11b10Float,
        // R8G8B8A8_TYPELESS / _UNORM.
        27 | 28 => PixelFormat::Rgba8Unorm,
        // R8G8B8A8_UNORM_SRGB.
        29 => PixelFormat::Rgba8UnormSrgb,
        // R32_FLOAT_X8X24_TYPELESS and R32_FLOAT.
        20 | 40 => PixelFormat::R32Float,
        // R32G32_FLOAT / _UINT share a shape; only the sampling path reads them.
        15 | 16 => PixelFormat::Rg32Float,
        // D32_FLOAT.
        39 => PixelFormat::Depth32Float,
        // D16_UNORM.
        54 => PixelFormat::Depth16Unorm,
        // R16_FLOAT / R16_TYPELESS.
        52 | 53 => PixelFormat::R16Float,
        // R8G8_UNORM / R16G16_TYPELESS.
        32 | 48 => PixelFormat::Rg16Float,
        // B8G8R8A8_TYPELESS / _UNORM and B8G8R8X8_UNORM.
        87 | 88 | 90 => PixelFormat::Bgra8Unorm,
        // B8G8R8A8_UNORM_SRGB.
        91 => PixelFormat::Bgra8UnormSrgb,
        _ => return None,
    })
}

/// The texture usage a `D3D11_BIND_*` mask implies.
pub(crate) fn texture_usage(bind: u32) -> TextureUsage {
    let mut usage = TextureUsage::SHADER_READ;
    // D3D11_BIND_RENDER_TARGET.
    if bind & 0x20 != 0 {
        usage = usage | TextureUsage::RENDER_TARGET;
    }
    // D3D11_BIND_DEPTH_STENCIL: a depth texture is an attachment, not a blit
    // destination, which `RENDER_TARGET` already expresses.
    if bind & 0x40 != 0 {
        usage = usage | TextureUsage::RENDER_TARGET;
    }
    // D3D11_BIND_UNORDERED_ACCESS.
    if bind & 0x80 != 0 {
        usage = usage | TextureUsage::SHADER_WRITE;
    }
    usage
}

/// The Metal vertex format for a `DXGI_FORMAT` input element.
pub(crate) fn vertex_format(format: u32) -> Option<VertexFormat> {
    Some(match format {
        // R32G32B32A32_FLOAT.
        2 => VertexFormat::Float4,
        // R32G32B32_FLOAT.
        6 => VertexFormat::Float3,
        // R32G32_FLOAT.
        15 => VertexFormat::Float2,
        // R32_FLOAT.
        40 => VertexFormat::Float1,
        // R16G16B16A16_FLOAT / _UNORM.
        10 | 11 => VertexFormat::Half4,
        // R16G16_FLOAT / _UNORM.
        33 | 34 => VertexFormat::Half2,
        // R8G8B8A8_UNORM / _TYPELESS / _UNORM_SRGB / _SNORM.
        27..=30 => VertexFormat::UChar4Normalized,
        // R16G16_SINT / _UINT / _SNORM and R8G8_UNORM / _UINT.
        35..=37 | 48 | 49 => VertexFormat::Short2,
        // R32_UINT.
        41 => VertexFormat::UInt1,
        _ => return None,
    })
}

/// The topology class of a `D3D11_PRIMITIVE_TOPOLOGY` value: `1` point, `2`
/// line, `4` triangle.
pub(crate) fn topology_class(topology: u32) -> u32 {
    match topology {
        1 => 1,
        2..=3 => 2,
        _ => 4,
    }
}

/// The `safe_metal` pipeline topology for a topology class.
pub(crate) fn pipeline_topology(class: u32) -> PrimitiveTopology {
    match class {
        1 => PrimitiveTopology::Point,
        2 => PrimitiveTopology::Line,
        _ => PrimitiveTopology::Triangle,
    }
}

/// The `safe_metal` primitive for a `D3D11_PRIMITIVE_TOPOLOGY` value.
pub(crate) fn primitive(topology: u32) -> safe_metal::render::PrimitiveType {
    use safe_metal::render::PrimitiveType;
    match topology {
        1 => PrimitiveType::Point,
        2 => PrimitiveType::Line,
        3 => PrimitiveType::LineStrip,
        5 => PrimitiveType::TriangleStrip,
        _ => PrimitiveType::Triangle,
    }
}

/// The Metal index width of a `DXGI_FORMAT` index buffer.
pub(crate) fn index_type(format: u32) -> IndexType {
    if format == DXGI_R16_UINT || format == 56 {
        IndexType::U16
    } else {
        IndexType::U32
    }
}

/// The Metal fill mode for a `D3D11_FILL_MODE`.
pub(crate) fn fill_mode(mode: u32) -> FillMode {
    if mode == 2 {
        FillMode::Lines
    } else {
        FillMode::Fill
    }
}

/// The Metal cull mode for a `D3D11_CULL_MODE`.
pub(crate) fn cull_mode(mode: u32) -> safe_metal::render::CullMode {
    match mode {
        2 => safe_metal::render::CullMode::Front,
        3 => safe_metal::render::CullMode::Back,
        _ => safe_metal::render::CullMode::None,
    }
}

/// The Metal winding for `RasterizerDesc::front_counter_clockwise`.
pub(crate) fn winding(desc: RasterizerDesc) -> safe_metal::render::Winding {
    if desc.front_counter_clockwise {
        safe_metal::render::Winding::CounterClockwise
    } else {
        safe_metal::render::Winding::Clockwise
    }
}

/// A `D3D11_COMPARISON_FUNC` as a Metal depth compare function.
pub(crate) fn compare_function(compare: u32) -> CompareFunction {
    match compare {
        1 => CompareFunction::Never,
        2 => CompareFunction::Less,
        3 => CompareFunction::Equal,
        4 => CompareFunction::LessEqual,
        5 => CompareFunction::Greater,
        6 => CompareFunction::NotEqual,
        7 => CompareFunction::GreaterEqual,
        _ => CompareFunction::Always,
    }
}

/// A `D3D11_COMPARISON_FUNC` as a Metal sampler compare function.
fn sampler_compare(compare: u32) -> Option<SamplerCompare> {
    Some(match compare {
        1 => SamplerCompare::Never,
        2 => SamplerCompare::Less,
        3 => SamplerCompare::Equal,
        4 => SamplerCompare::LessEqual,
        5 => SamplerCompare::Greater,
        6 => SamplerCompare::NotEqual,
        7 => SamplerCompare::GreaterEqual,
        8 => SamplerCompare::Always,
        _ => return None,
    })
}

/// A `D3D11_TEXTURE_ADDRESS_*` mode as a Metal address mode.
fn address_mode(mode: u32) -> AddressMode {
    match mode {
        2 => AddressMode::MirrorRepeat,
        3 => AddressMode::ClampToBorderColor,
        4 => AddressMode::ClampToEdge,
        _ => AddressMode::ClampToEdge,
    }
}

/// The Metal sampler for a D3D11 sampler description.
pub(crate) fn sampler_descriptor(desc: SamplerDesc) -> SamplerDescriptor {
    // `D3D11_FILTER` packs the three filters into three bits: bit 0 selects
    // point vs linear for min/mag, bit 2 adds the mip filter, and bit 6 marks
    // anisotropic (which always samples linearly).
    let anisotropic = desc.filter & 0x40 != 0;
    let (min, mag) = if anisotropic || desc.filter & 1 == 0 {
        (Filter::Linear, Filter::Linear)
    } else {
        (Filter::Nearest, Filter::Nearest)
    };
    let mip = if anisotropic || desc.filter & 4 == 0 {
        MipFilter::Linear
    } else {
        MipFilter::Nearest
    };
    let mut descriptor = SamplerDescriptor::new()
        .with_min_filter(min)
        .with_mag_filter(mag)
        .with_mip_filter(mip)
        .with_max_anisotropy(desc.max_anisotropy.clamp(1, 16))
        .with_lod_range(desc.min_lod.max(0.0), desc.max_lod.max(desc.min_lod));
    if let Some(compare) = sampler_compare(desc.comparison) {
        descriptor = descriptor.with_compare(compare);
    }
    descriptor.with_address_mode_uvw(
        address_mode(desc.address_u),
        address_mode(desc.address_v),
        address_mode(desc.address_w),
    )
}

/// The colour attachment for a D3D11 blend description and an attachment format.
pub(crate) fn blend_attachment(desc: BlendDesc, format: PixelFormat) -> ColorAttachment {
    let attachment = ColorAttachment::new(format);
    let attachment = if desc.enable {
        attachment.with_blending(blend_state(desc))
    } else {
        attachment
    };
    attachment.with_write_mask(write_mask(desc.write_mask))
}

/// The Metal blend state for a D3D11 blend description.
pub(crate) fn blend_state(desc: BlendDesc) -> BlendState {
    BlendState {
        src_rgb: blend_factor(desc.src_blend),
        dst_rgb: blend_factor(desc.dst_blend),
        rgb_op: blend_operation(desc.blend_op),
        src_alpha: blend_factor(desc.src_blend_alpha),
        dst_alpha: blend_factor(desc.dst_blend_alpha),
        alpha_op: blend_operation(desc.blend_op_alpha),
    }
}

/// One `D3D11_BLEND` factor as a Metal blend factor.
fn blend_factor(factor: u32) -> BlendFactor {
    match factor {
        1 => BlendFactor::Zero,
        2 => BlendFactor::One,
        3 => BlendFactor::SourceColor,
        4 => BlendFactor::OneMinusSourceColor,
        5 => BlendFactor::SourceAlpha,
        6 => BlendFactor::OneMinusSourceAlpha,
        7 => BlendFactor::DestinationAlpha,
        8 => BlendFactor::OneMinusDestinationAlpha,
        9 => BlendFactor::DestinationColor,
        10 => BlendFactor::OneMinusDestinationColor,
        11 => BlendFactor::SourceAlphaSaturated,
        14 => BlendFactor::ConstantColor,
        15 => BlendFactor::OneMinusConstantColor,
        16 => BlendFactor::ConstantAlpha,
        17 => BlendFactor::OneMinusConstantAlpha,
        _ => BlendFactor::One,
    }
}

/// One `D3D11_BLEND_OP` as a Metal blend operation.
fn blend_operation(operation: u32) -> BlendOperation {
    match operation {
        2 => BlendOperation::Subtract,
        3 => BlendOperation::ReverseSubtract,
        4 => BlendOperation::Min,
        5 => BlendOperation::Max,
        _ => BlendOperation::Add,
    }
}

/// A `D3D11_COLOR_WRITE_ENABLE` mask as a Metal write mask.
///
/// A zero mask is D3D11's "no blend state bound" default, which writes every
/// channel, so it maps to `ALL` rather than to nothing.
pub(crate) fn write_mask(mask: u8) -> ColorWriteMask {
    if mask & 0xF == 0 {
        return ColorWriteMask::ALL;
    }
    let mut out = ColorWriteMask::NONE;
    if mask & 1 != 0 {
        out = out | ColorWriteMask::RED;
    }
    if mask & 2 != 0 {
        out = out | ColorWriteMask::GREEN;
    }
    if mask & 4 != 0 {
        out = out | ColorWriteMask::BLUE;
    }
    if mask & 8 != 0 {
        out = out | ColorWriteMask::ALPHA;
    }
    out
}

/// The render pipeline descriptor a `PipelineKey` describes, minus the vertex
/// descriptor and colour attachment (which the caller adds).
pub(crate) fn render_pipeline_descriptor(
    vertex: Function,
    fragment: Function,
    key: &PipelineKey,
) -> RenderPipelineDescriptor {
    RenderPipelineDescriptor::new(vertex)
        .with_fragment_function(fragment)
        .with_primitive_topology(pipeline_topology(key.topology))
        .with_sample_count(key.sample_count.max(1))
}
