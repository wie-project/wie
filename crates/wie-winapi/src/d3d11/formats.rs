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

use safe_metal::depth_stencil::{CompareFunction, StencilDescriptor, StencilOp};
use safe_metal::library::Function;
use safe_metal::pipeline::{
    BlendFactor, BlendOperation, BlendState, ColorAttachment, ColorWriteMask, PrimitiveTopology,
    RenderPipelineDescriptor, VertexFormat,
};
use safe_metal::render::{FillMode, IndexType};
use safe_metal::sampler::{
    AddressMode, BorderColor, CompareFunction as SamplerCompare, Filter, MipFilter,
    SamplerDescriptor,
};
use safe_metal::texture::{PixelFormat, TextureUsage};

use super::encode::PipelineKey;
use super::state::{RasterizerDesc, SamplerDesc, StencilFace, TargetBlend};

/// Format `DXGI_FORMAT_B8G8R8A8_UNORM`: the format a swap chain target always
/// has, whatever format the guest created its view with.
pub(crate) const DXGI_B8G8R8A8_UNORM: u32 = 87;

/// Format `DXGI_FORMAT_R16_UINT`.
pub(crate) const DXGI_R16_UINT: u32 = 57;

/// `D3D11_BIND_DEPTH_STENCIL`.
pub(crate) const BIND_DEPTH_STENCIL: u32 = 0x40;

/// The Metal pixel format for a `DXGI_FORMAT`, or `None` when WIE has no
/// counterpart (a three-channel, video or packed format it never creates a
/// texture for).
///
/// A typeless parent answers with the layout its commonest typed child has;
/// [`resource_format`] is what tells a depth buffer from a colour texture.
pub(crate) fn pixel_format(format: u32) -> Option<PixelFormat> {
    use PixelFormat as P;
    Some(match format {
        // R32G32B32A32 typeless, float, uint, sint.
        1 | 2 => P::Rgba32Float,
        3 => P::Rgba32Uint,
        4 => P::Rgba32Sint,
        // R16G16B16A16 typeless, float, unorm, uint, snorm, sint.
        9 | 10 => P::Rgba16Float,
        11 => P::Rgba16Unorm,
        12 => P::Rgba16Uint,
        13 => P::Rgba16Snorm,
        14 => P::Rgba16Sint,
        // R32G32 typeless, float, uint, sint.
        15 | 16 => P::Rg32Float,
        17 => P::Rg32Uint,
        18 => P::Rg32Sint,
        // The R32G8X24 and R24G8 families. Metal on Apple silicon has no
        // D24S8, so both depths land on the 32-bit float depth-stencil format,
        // as `d3d12` maps them too.
        19..=22 | 44..=47 => P::Depth32FloatStencil8,
        // R10G10B10A2 typeless, unorm, uint.
        23 | 24 => P::Rgb10a2Unorm,
        25 => P::Rgb10a2Uint,
        // R11G11B10_FLOAT.
        26 => P::Rg11b10Float,
        // R8G8B8A8 typeless, unorm, unorm_srgb, uint, snorm, sint.
        27 | 28 => P::Rgba8Unorm,
        29 => P::Rgba8UnormSrgb,
        30 => P::Rgba8Uint,
        31 => P::Rgba8Snorm,
        32 => P::Rgba8Sint,
        // R16G16 typeless, float, unorm, uint, snorm, sint.
        33 | 34 => P::Rg16Float,
        35 => P::Rg16Unorm,
        36 => P::Rg16Uint,
        37 => P::Rg16Snorm,
        38 => P::Rg16Sint,
        // R32 typeless and float, D32_FLOAT, R32 uint, sint.
        39 | 41 => P::R32Float,
        40 => P::Depth32Float,
        42 => P::R32Uint,
        43 => P::R32Sint,
        // R8G8 typeless, unorm, uint, snorm, sint.
        48 | 49 => P::Rg8Unorm,
        50 => P::Rg8Uint,
        51 => P::Rg8Snorm,
        52 => P::Rg8Sint,
        // R16 typeless, float, D16_UNORM, R16 unorm, uint, snorm, sint.
        53 | 54 => P::R16Float,
        55 => P::Depth16Unorm,
        56 => P::R16Unorm,
        57 => P::R16Uint,
        58 => P::R16Snorm,
        59 => P::R16Sint,
        // R8 typeless, unorm, uint, snorm, sint, and A8_UNORM.
        60 | 61 => P::R8Unorm,
        62 => P::R8Uint,
        63 => P::R8Snorm,
        64 => P::R8Sint,
        65 => P::A8Unorm,
        // R9G9B9E5_SHAREDEXP.
        67 => P::Rgb9e5Float,
        // BC1 to BC5: typeless, unorm, then srgb or snorm.
        70 | 71 => P::Bc1Rgba,
        72 => P::Bc1RgbaSrgb,
        73 | 74 => P::Bc2Rgba,
        75 => P::Bc2RgbaSrgb,
        76 | 77 => P::Bc3Rgba,
        78 => P::Bc3RgbaSrgb,
        79 | 80 => P::Bc4RUnorm,
        81 => P::Bc4RSnorm,
        82 | 83 => P::Bc5RgUnorm,
        84 => P::Bc5RgSnorm,
        // B5G6R5_UNORM, B5G5R5A1_UNORM.
        85 => P::B5G6R5Unorm,
        86 => P::Bgr5a1Unorm,
        // B8G8R8A8 and B8G8R8X8: unorm, typeless, unorm_srgb.
        87 | 88 | 90 | 92 => P::Bgra8Unorm,
        91 | 93 => P::Bgra8UnormSrgb,
        // BC6H typeless, uf16, sf16; BC7 typeless, unorm, srgb.
        94 | 95 => P::Bc6HUfloat,
        96 => P::Bc6HFloat,
        97 | 98 => P::Bc7RgbaUnorm,
        99 => P::Bc7RgbaUnormSrgb,
        _ => return None,
    })
}

/// The Metal format a *resource* is stored in: [`pixel_format`], except that a
/// typeless single-channel resource bound as a depth buffer is one.
pub(crate) fn resource_format(format: u32, bind: u32) -> Option<PixelFormat> {
    let depth = bind & BIND_DEPTH_STENCIL != 0;
    match format {
        39 | 41 if depth => Some(PixelFormat::Depth32Float),
        53 | 56 if depth => Some(PixelFormat::Depth16Unorm),
        _ => pixel_format(format),
    }
}

/// Bytes one texel of `format` has in guest memory, or one 4x4 block of a
/// block-compressed format; `None` for a format WIE does not size.
///
/// The guest's layout, not Metal's: `D24_UNORM_S8_UINT` is four bytes here
/// although the texture behind it is `Depth32FloatStencil8`.
pub(crate) fn texel_bytes(format: u32) -> Option<u32> {
    Some(match format {
        5..=8 => 12,
        19..=22 => 8,
        44..=47 => 4,
        _ => pixel_format(format)?.bytes_per_pixel_or_block(),
    })
}

/// Edge in texels of one block of `format`: 4 for the BC family, else 1.
pub(crate) const fn block_edge(format: u32) -> u32 {
    match format {
        70..=84 | 94..=99 => 4,
        _ => 1,
    }
}

/// Whether `format` is a typeless parent, which a resource may have but a view
/// may not.
const fn is_typeless(format: u32) -> bool {
    matches!(
        format,
        1 | 5
            | 9
            | 15
            | 19
            | 23
            | 27
            | 33
            | 39
            | 44
            | 48
            | 53
            | 60
            | 70
            | 73
            | 76
            | 79
            | 82
            | 90
            | 92
            | 94
            | 97
    )
}

/// The `D3D11_FORMAT_SUPPORT` bits of `format`.
///
/// `0` for a format WIE does not model, which `CheckFormatSupport` reports as a
/// failure: the answer a guest branches on before creating a texture. The bits
/// are what the replay really does with the Metal counterpart, because ANGLE
/// builds its whole texture-capability table from them.
pub(crate) fn format_support(format: u32) -> u32 {
    const BUFFER: u32 = 0x1;
    const IA_VERTEX_BUFFER: u32 = 0x2;
    const IA_INDEX_BUFFER: u32 = 0x4;
    const TEXTURE_1D: u32 = 0x10;
    const TEXTURE_2D: u32 = 0x20;
    const TEXTURE_3D: u32 = 0x40;
    const TEXTURE_CUBE: u32 = 0x80;
    const SHADER_LOAD: u32 = 0x100;
    const SHADER_SAMPLE: u32 = 0x200;
    const SHADER_SAMPLE_COMPARISON: u32 = 0x400;
    const MIP: u32 = 0x1000;
    const MIP_AUTOGEN: u32 = 0x2000;
    const RENDER_TARGET: u32 = 0x4000;
    const BLENDABLE: u32 = 0x8000;
    const DEPTH_STENCIL: u32 = 0x1_0000;
    const CPU_LOCKABLE: u32 = 0x2_0000;
    const MULTISAMPLE_RESOLVE: u32 = 0x4_0000;
    const DISPLAY: u32 = 0x8_0000;
    const CAST_WITHIN_BIT_LAYOUT: u32 = 0x10_0000;
    const MULTISAMPLE_RENDERTARGET: u32 = 0x20_0000;
    const SHADER_GATHER: u32 = 0x80_0000;
    const VIDEO_PROCESSOR_OUTPUT: u32 = 0x1000_0000;

    // The planar video formats are not renderable in WIE, but they are the
    // formats Chromium's video paths probe once the video-device query
    // succeeds; zero support reads as a failure and would only move its error.
    // They answer the video-processor bit alone: `CheckVideoProcessorFormat`
    // still reports none, which is what keeps the video path off.
    // (`DXGI_FORMAT_NV12` = 103, `DXGI_FORMAT_P010` = 104.)
    if format == 103 || format == 104 {
        return VIDEO_PROCESSOR_OUTPUT;
    }
    let vertex = if vertex_format(format).is_some() {
        BUFFER | IA_VERTEX_BUFFER
    } else {
        0
    };
    let Some(metal) = pixel_format(format) else {
        return vertex;
    };
    let mut support = vertex | TEXTURE_2D | TEXTURE_CUBE | MIP | CPU_LOCKABLE;
    if format == DXGI_R16_UINT || format == 42 {
        support |= IA_INDEX_BUFFER;
    }
    if is_typeless(format) {
        return support | TEXTURE_1D | TEXTURE_3D | CAST_WITHIN_BIT_LAYOUT;
    }
    // D32_FLOAT, D32_FLOAT_S8X24, D24_UNORM_S8, D16_UNORM.
    if matches!(format, 20 | 40 | 45 | 55) {
        return support | DEPTH_STENCIL | MULTISAMPLE_RENDERTARGET;
    }
    // The shader-visible halves of a depth resource.
    if matches!(format, 21 | 46) {
        return support | SHADER_LOAD | SHADER_SAMPLE | SHADER_SAMPLE_COMPARISON;
    }
    if matches!(format, 22 | 47) {
        return support | SHADER_LOAD;
    }
    support |= SHADER_LOAD;
    if metal.is_compressed() {
        return support | SHADER_SAMPLE | SHADER_GATHER | TEXTURE_3D;
    }
    support |= TEXTURE_1D | TEXTURE_3D | CAST_WITHIN_BIT_LAYOUT;
    let integer = is_integer(format);
    if !integer {
        support |= SHADER_SAMPLE | SHADER_GATHER;
    }
    // Everything but the shared-exponent format is an attachment.
    if format != 67 {
        support |= RENDER_TARGET | MULTISAMPLE_RENDERTARGET;
        if !integer {
            support |= BLENDABLE | MIP_AUTOGEN | MULTISAMPLE_RESOLVE;
        }
    }
    if matches!(format, 41 | 56) {
        support |= SHADER_SAMPLE_COMPARISON;
    }
    if matches!(format, 10 | 24 | 28 | 29 | 87 | 91) {
        support |= DISPLAY;
    }
    support
}

/// Whether `format`'s channels reach a shader as unnormalized integers.
const fn is_integer(format: u32) -> bool {
    matches!(
        format,
        3 | 4
            | 7
            | 8
            | 12
            | 14
            | 17
            | 18
            | 25
            | 30
            | 32
            | 36
            | 38
            | 42
            | 43
            | 50
            | 52
            | 57
            | 59
            | 62
            | 64
    )
}

/// The texture usage a resource needs for `D3D11_BIND_*` mask `bind`.
///
/// Every texture can be read through a view of another format, which is what a
/// typeless resource and an sRGB view are for. Render-target usage follows the
/// format rather than the mask, because a resolve destination and a mip chain
/// are written through an attachment whether or not the guest asked for one.
pub(crate) fn texture_usage(bind: u32, format: PixelFormat) -> TextureUsage {
    let mut usage = TextureUsage::SHADER_READ | TextureUsage::PIXEL_FORMAT_VIEW;
    if !format.is_compressed() && format != PixelFormat::Rgb9e5Float {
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
    use VertexFormat as V;
    Some(match format {
        2 => V::Float4,
        3 => V::UInt4,
        4 => V::Int4,
        6 => V::Float3,
        7 => V::UInt3,
        8 => V::Int3,
        10 => V::Half4,
        11 => V::UShort4Normalized,
        12 => V::UShort4,
        13 => V::Short4Normalized,
        14 => V::Short4,
        16 => V::Float2,
        17 => V::UInt2,
        18 => V::Int2,
        24 => V::UInt1010102Normalized,
        28 => V::UChar4Normalized,
        30 => V::UChar4,
        31 => V::Char4Normalized,
        32 => V::Char4,
        34 => V::Half2,
        35 => V::UShort2Normalized,
        36 => V::UShort2,
        37 => V::Short2Normalized,
        38 => V::Short2,
        41 => V::Float1,
        42 => V::UInt1,
        43 => V::Int1,
        49 => V::UChar2Normalized,
        50 => V::UChar2,
        51 => V::Char2Normalized,
        52 => V::Char2,
        54 => V::Half1,
        56 => V::UShort1Normalized,
        57 => V::UShort1,
        58 => V::Short1Normalized,
        59 => V::Short1,
        61 => V::UChar1Normalized,
        62 => V::UChar1,
        63 => V::Char1Normalized,
        64 => V::Char1,
        87 => V::UChar4NormalizedBgra,
        _ => return None,
    })
}

/// The component class a `DXGI_FORMAT` input element delivers to the shader,
/// which the translated input's declared type must match.
pub(crate) fn vertex_component(format: u32) -> crate::gpu::shader::ComponentType {
    use crate::gpu::shader::ComponentType;
    match format {
        4 | 8 | 14 | 18 | 32 | 38 | 43 | 52 | 59 | 64 => ComponentType::Sint,
        _ if is_integer(format) => ComponentType::Uint,
        _ => ComponentType::Float,
    }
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
    if format == DXGI_R16_UINT {
        IndexType::U16
    } else {
        IndexType::U32
    }
}

/// The byte size of one index of an index buffer with this format.
pub(crate) fn index_size(format: u32) -> u64 {
    if index_type(format) == IndexType::U16 {
        2
    } else {
        4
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

/// A `D3D11_STENCIL_OP` as a Metal stencil operation.
fn stencil_op(operation: u32) -> StencilOp {
    match operation {
        2 => StencilOp::Zero,
        3 => StencilOp::Replace,
        4 => StencilOp::IncrementClamp,
        5 => StencilOp::DecrementClamp,
        6 => StencilOp::Invert,
        7 => StencilOp::IncrementWrap,
        8 => StencilOp::DecrementWrap,
        _ => StencilOp::Keep,
    }
}

/// One face's Metal stencil test.
pub(crate) fn stencil_descriptor(face: StencilFace, masks: (u8, u8)) -> StencilDescriptor {
    StencilDescriptor {
        compare: compare_function(face.compare),
        stencil_fail: stencil_op(face.fail),
        depth_fail: stencil_op(face.depth_fail),
        depth_stencil_pass: stencil_op(face.pass),
        read_mask: u32::from(masks.0),
        write_mask: u32::from(masks.1),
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
        1 => AddressMode::Repeat,
        // MIRROR_ONCE has no `safe-metal` counterpart; it agrees with MIRROR on
        // the one mirrored tile it defines.
        2 | 5 => AddressMode::MirrorRepeat,
        4 => AddressMode::ClampToBorderColor,
        // CLAMP is 3 and D3D11's own default.
        _ => AddressMode::ClampToEdge,
    }
}

/// The Metal border colour nearest a D3D11 one: Metal has three fixed colours.
fn border_color(color: [f32; 4]) -> BorderColor {
    let [red, _, _, alpha] = color;
    if alpha < 0.5 {
        BorderColor::TransparentBlack
    } else if red < 0.5 {
        BorderColor::OpaqueBlack
    } else {
        BorderColor::OpaqueWhite
    }
}

/// The Metal sampler for a D3D11 sampler description.
pub(crate) fn sampler_descriptor(desc: SamplerDesc) -> SamplerDescriptor {
    // `D3D11_FILTER`: bit 0 is a linear mip filter, bit 2 a linear mag filter,
    // bit 4 a linear min filter, bit 6 anisotropic (which sets all three), and
    // bit 7 makes it a comparison sampler.
    let linear = |bit: u32| {
        if desc.filter & bit != 0 {
            Filter::Linear
        } else {
            Filter::Nearest
        }
    };
    let mip = if desc.filter & 0x1 != 0 {
        MipFilter::Linear
    } else {
        MipFilter::Nearest
    };
    let anisotropy = if desc.filter & 0x40 != 0 {
        desc.max_anisotropy.clamp(1, 16)
    } else {
        1
    };
    let min_lod = desc.min_lod.max(0.0);
    let mut descriptor = SamplerDescriptor::new()
        .with_min_filter(linear(0x10))
        .with_mag_filter(linear(0x4))
        .with_mip_filter(mip)
        .with_max_anisotropy(anisotropy)
        .with_lod_range(min_lod, desc.max_lod.max(min_lod))
        .with_border_color(border_color(desc.border_color));
    if desc.filter & 0x80 != 0
        && let Some(compare) = sampler_compare(desc.comparison)
    {
        descriptor = descriptor.with_compare(compare);
    }
    descriptor.with_address_mode_uvw(
        address_mode(desc.address_u),
        address_mode(desc.address_v),
        address_mode(desc.address_w),
    )
}

/// The colour attachment for one render target's blend parameters and format.
fn blend_attachment(desc: TargetBlend, format: PixelFormat) -> ColorAttachment {
    let attachment = ColorAttachment::new(format);
    let attachment = if desc.enable {
        attachment.with_blending(blend_state(desc))
    } else {
        attachment
    };
    attachment.with_write_mask(write_mask(desc.write_mask))
}

/// The Metal blend state for a D3D11 blend description.
fn blend_state(desc: TargetBlend) -> BlendState {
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
        16 => BlendFactor::Source1Color,
        17 => BlendFactor::OneMinusSource1Color,
        18 => BlendFactor::Source1Alpha,
        19 => BlendFactor::OneMinusSource1Alpha,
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
/// Zero writes nothing, which is how a guest draws stencil only; "no blend state
/// bound" writes every channel through [`TargetBlend`]'s own default.
fn write_mask(mask: u8) -> ColorWriteMask {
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
/// descriptor (which the caller adds).
///
/// Metal validates a pass's attachments against the pipeline's declared formats,
/// so every colour and depth attachment the draw has must appear here.
pub(crate) fn render_pipeline_descriptor(
    vertex: Function,
    fragment: Option<Function>,
    key: &PipelineKey,
) -> RenderPipelineDescriptor {
    let mut descriptor = RenderPipelineDescriptor::new(vertex)
        .with_primitive_topology(pipeline_topology(key.topology))
        .with_sample_count(key.attachments.samples.max(1))
        .with_alpha_to_coverage(key.blend.alpha_to_coverage);
    if let Some(fragment) = fragment {
        descriptor = descriptor.with_fragment_function(fragment);
    }
    let targets = key.attachments.colors.iter().zip(key.blend.targets);
    for (index, (format, blend)) in targets.enumerate() {
        if let Some(format) = format {
            descriptor = descriptor.with_color_attachment(index, blend_attachment(blend, *format));
        }
    }
    if let Some(format) = key.attachments.depth {
        descriptor = descriptor.with_depth_format(format);
        if format.has_stencil() {
            descriptor = descriptor.with_stencil_format(format);
        }
    }
    descriptor
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ANGLE marks a format renderable from bit `0x4000` and filterable from
    /// `0x200`; without them it has no RGBA8 framebuffer at all.
    #[test]
    fn format_support_reports_what_the_header_bits_mean() {
        let rgba8 = format_support(28);
        assert_eq!(rgba8 & 0x4000, 0x4000, "render target");
        assert_eq!(rgba8 & 0x8000, 0x8000, "blendable");
        assert_eq!(rgba8 & 0x220, 0x220, "a sampled 2D texture");
        assert_eq!(rgba8 & 0x1_0000, 0, "not a depth buffer");
        assert_eq!(
            format_support(45) & 0x1_4000,
            0x1_0000,
            "D24S8 is depth only"
        );
        assert_eq!(
            format_support(30) & 0x8200,
            0,
            "uint is neither filtered nor blended"
        );
        assert_eq!(format_support(57) & 0x4, 0x4, "R16_UINT indexes");
        assert_eq!(format_support(71) & 0x4000, 0, "BC1 is not renderable");
        assert_eq!(format_support(0xDEAD), 0);
    }

    /// The guest-side sizes a `Map` pitch and an upload are computed from.
    #[test]
    fn texel_sizes_match_the_dxgi_layouts() {
        for (format, bytes) in [
            (2, 16),
            (6, 12),
            (14, 8),
            (18, 8),
            (20, 8),
            (26, 4),
            (32, 4),
            (45, 4),
            (52, 2),
            (58, 2),
            (65, 1),
            (71, 8),
            (77, 16),
            (85, 2),
            (91, 4),
        ] {
            assert_eq!(texel_bytes(format), Some(bytes), "DXGI_FORMAT {format}");
        }
        assert_eq!(texel_bytes(0), None);
    }

    /// The three filter bits are independent, and point filtering is zero.
    #[test]
    fn sampler_filters_and_addresses_decode_by_bit() {
        let sampler = |filter, address| {
            sampler_descriptor(SamplerDesc {
                filter,
                address_u: address,
                ..SamplerDesc::new()
            })
        };
        let point = sampler(0, 1);
        assert_eq!(point.min_filter(), Filter::Nearest);
        assert_eq!(point.mip_filter(), MipFilter::Nearest);
        assert_eq!(point.address_modes().0, AddressMode::Repeat);
        let mag_only = sampler(0x4, 3);
        assert_eq!(mag_only.min_filter(), Filter::Nearest);
        assert_eq!(mag_only.mag_filter(), Filter::Linear);
        assert_eq!(mag_only.address_modes().0, AddressMode::ClampToEdge);
        assert_eq!(sampler(0x15, 4).mip_filter(), MipFilter::Linear);
    }
}
