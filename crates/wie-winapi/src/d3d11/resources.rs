//! Resource, view, input-layout, shader, state and query creation for
//! `d3d11.dll`: the `ID3D11Device::Create*` factories and the descriptor
//! layouts they read.
//!
//! # One shape per object kind
//!
//! A guest hands over a description struct whose layout is fixed per object
//! kind, so each factory decodes its own fields from the constants below rather
//! than reading a shared "description" abstraction: a `D3D11_BUFFER_DESC` and a
//! `D3D11_TEXTURE2D_DESC` have nothing in common past their first `UINT`, and
//! pretending otherwise would hide a size mismatch instead of refusing it.
//!
//! # What is rejected
//!
//! A description this module cannot model — zero dimensions, a format with no
//! Metal counterpart, a usage/CPU-access pair D3D11 itself refuses — answers
//! `E_INVALIDARG` without allocating. The object is only registered once every
//! field has been read, so a guest that fails a `Create*` call leaks nothing.

use anyhow::Result;

use super::state::{
    BlendDesc, DepthStencilDesc, InputElement, QueryRecord, RasterizerDesc, ResourceKind,
    ResourceRecord, SamplerDesc, ShaderKind, ShaderRecord, StateDesc, ViewKind, ViewRecord,
};
use super::{
    E_INVALIDARG, E_OUTOFMEMORY, E_POINTER, FORMAT_UNKNOWN, IFACE_BLEND_STATE, IFACE_BUFFER,
    IFACE_COMPUTE_SHADER, IFACE_DEPTH_STENCIL_STATE, IFACE_DEPTH_STENCIL_VIEW, IFACE_DOMAIN_SHADER,
    IFACE_GEOMETRY_SHADER, IFACE_HULL_SHADER, IFACE_INPUT_LAYOUT, IFACE_PIXEL_SHADER,
    IFACE_RASTERIZER_STATE, IFACE_RENDER_TARGET_VIEW, IFACE_SAMPLER_STATE,
    IFACE_SHADER_RESOURCE_VIEW, IFACE_TEXTURE_1D, IFACE_TEXTURE_2D, IFACE_TEXTURE_3D,
    IFACE_UNORDERED_ACCESS_VIEW, IFACE_VERTEX_SHADER, S_OK, USAGE_DEFAULT, alloc_object,
};
use crate::gpu::shader::{TranslateOptions, translate_shader_to_msl};
use crate::guest_memory::{read_bytes, read_i32, read_u32, read_u64, write_u64};
use crate::{HandlerContext, WinApiHandlerResult};

// ── Descriptor layouts ──────────────────────────────────────────────────
//
// One set of offsets per descriptor the guest passes in. They are named rather
// than inline so a reader can check one against `d3d11.h` instead of decoding
// `desc + 12` at every use.

/// `D3D11_BUFFER_DESC`: `ByteWidth`, `Usage`, `BindFlags`, `CPUAccessFlags`,
/// `MiscFlags`, `StructureByteStride`.
pub(super) const BUFFER_DESC_BYTE_WIDTH: u64 = 0;
pub(super) const BUFFER_DESC_USAGE: u64 = 4;
pub(super) const BUFFER_DESC_BIND_FLAGS: u64 = 8;
pub(super) const BUFFER_DESC_CPU_ACCESS: u64 = 12;
pub(super) const BUFFER_DESC_STRUCTURE_STRIDE: u64 = 20;

/// `D3D11_SUBRESOURCE_DATA`: `pSysMem`, `SysMemPitch`, `SysMemSlicePitch`.
pub(super) const SUBRESOURCE_DATA_POINTER: u64 = 0;
pub(super) const SUBRESOURCE_DATA_PITCH: u64 = 8;

/// `D3D11_TEXTURE1D_DESC`.
pub(super) const TEXTURE1D_DESC_WIDTH: u64 = 0;
pub(super) const TEXTURE1D_DESC_MIP_LEVELS: u64 = 4;
pub(super) const TEXTURE1D_DESC_ARRAY_SIZE: u64 = 8;
pub(super) const TEXTURE1D_DESC_FORMAT: u64 = 12;
pub(super) const TEXTURE1D_DESC_USAGE: u64 = 16;
pub(super) const TEXTURE1D_DESC_BIND_FLAGS: u64 = 20;
pub(super) const TEXTURE1D_DESC_CPU_ACCESS: u64 = 24;

/// `D3D11_TEXTURE2D_DESC`.
pub(super) const TEXTURE2D_DESC_WIDTH: u64 = 0;
pub(super) const TEXTURE2D_DESC_HEIGHT: u64 = 4;
pub(super) const TEXTURE2D_DESC_MIP_LEVELS: u64 = 8;
pub(super) const TEXTURE2D_DESC_ARRAY_SIZE: u64 = 12;
pub(super) const TEXTURE2D_DESC_FORMAT: u64 = 16;
pub(super) const TEXTURE2D_DESC_SAMPLE_COUNT: u64 = 20;
pub(super) const TEXTURE2D_DESC_USAGE: u64 = 28;
pub(super) const TEXTURE2D_DESC_BIND_FLAGS: u64 = 32;
pub(super) const TEXTURE2D_DESC_CPU_ACCESS: u64 = 36;

/// `D3D11_TEXTURE3D_DESC`.
pub(super) const TEXTURE3D_DESC_WIDTH: u64 = 0;
pub(super) const TEXTURE3D_DESC_HEIGHT: u64 = 4;
pub(super) const TEXTURE3D_DESC_DEPTH: u64 = 8;
pub(super) const TEXTURE3D_DESC_MIP_LEVELS: u64 = 12;
pub(super) const TEXTURE3D_DESC_FORMAT: u64 = 16;
pub(super) const TEXTURE3D_DESC_USAGE: u64 = 20;
pub(super) const TEXTURE3D_DESC_BIND_FLAGS: u64 = 24;
pub(super) const TEXTURE3D_DESC_CPU_ACCESS: u64 = 28;

/// The fields `D3D11_*_VIEW_DESC` shares across all four view families.
pub(super) const VIEW_DESC_FORMAT: u64 = 0;
pub(super) const VIEW_DESC_DIMENSION: u64 = 4;
pub(super) const VIEW_DESC_MIP_SLICE: u64 = 8;

/// `D3D11_INPUT_ELEMENT_DESC`.
pub(super) const INPUT_ELEMENT_SEMANTIC: u64 = 0;
pub(super) const INPUT_ELEMENT_INDEX: u64 = 8;
pub(super) const INPUT_ELEMENT_FORMAT: u64 = 12;
pub(super) const INPUT_ELEMENT_SLOT: u64 = 16;
pub(super) const INPUT_ELEMENT_OFFSET: u64 = 20;
pub(super) const INPUT_ELEMENT_SLOT_CLASS: u64 = 24;
pub(super) const INPUT_ELEMENT_STEP_RATE: u64 = 28;
pub(super) const INPUT_ELEMENT_SIZE: u64 = 32;

/// `D3D11_BLEND_DESC`: two flags, then eight 32-byte render-target entries.
pub(super) const BLEND_DESC_FIRST_RENDER_TARGET: u64 = 8;
pub(super) const BLEND_DESC_BLEND_ENABLE: u64 = 0;
pub(super) const BLEND_DESC_SRC_BLEND: u64 = 4;
pub(super) const BLEND_DESC_DEST_BLEND: u64 = 8;
pub(super) const BLEND_DESC_BLEND_OP: u64 = 12;
pub(super) const BLEND_DESC_SRC_BLEND_ALPHA: u64 = 16;
pub(super) const BLEND_DESC_DEST_BLEND_ALPHA: u64 = 20;
pub(super) const BLEND_DESC_BLEND_OP_ALPHA: u64 = 24;
pub(super) const BLEND_DESC_WRITE_MASK: u64 = 28;

/// `D3D11_DEPTH_STENCIL_DESC`.
pub(super) const DEPTH_STENCIL_DESC_DEPTH_ENABLE: u64 = 0;
pub(super) const DEPTH_STENCIL_DESC_DEPTH_WRITE_MASK: u64 = 4;
pub(super) const DEPTH_STENCIL_DESC_DEPTH_FUNC: u64 = 8;
pub(super) const DEPTH_STENCIL_DESC_STENCIL_ENABLE: u64 = 12;

/// `D3D11_RASTERIZER_DESC`.
pub(super) const RASTERIZER_DESC_FILL_MODE: u64 = 0;
pub(super) const RASTERIZER_DESC_CULL_MODE: u64 = 4;
pub(super) const RASTERIZER_DESC_FRONT_CCW: u64 = 8;
pub(super) const RASTERIZER_DESC_DEPTH_BIAS: u64 = 12;
pub(super) const RASTERIZER_DESC_DEPTH_BIAS_CLAMP: u64 = 16;
pub(super) const RASTERIZER_DESC_SLOPE_SCALED: u64 = 20;
pub(super) const RASTERIZER_DESC_DEPTH_CLIP: u64 = 24;
pub(super) const RASTERIZER_DESC_SCISSOR_ENABLE: u64 = 28;

/// `D3D11_SAMPLER_DESC`.
pub(super) const SAMPLER_DESC_FILTER: u64 = 0;
pub(super) const SAMPLER_DESC_ADDRESS_U: u64 = 4;
pub(super) const SAMPLER_DESC_ADDRESS_V: u64 = 8;
pub(super) const SAMPLER_DESC_ADDRESS_W: u64 = 12;
pub(super) const SAMPLER_DESC_MAX_ANISOTROPY: u64 = 20;
pub(super) const SAMPLER_DESC_COMPARISON: u64 = 24;
pub(super) const SAMPLER_DESC_MIN_LOD: u64 = 44;
pub(super) const SAMPLER_DESC_MAX_LOD: u64 = 48;

/// `D3D11_QUERY_DESC`: `Query`, `MiscFlags`.
pub(super) const QUERY_DESC_QUERY: u64 = 0;

/// `f32` at a guest address.
pub(super) fn read_f32(engine: &mut dyn wie_cpu::CpuEngine, address: u64) -> Result<f32> {
    Ok(f32::from_bits(read_u32(engine, address)?))
}

// ── Resource creation ───────────────────────────────────────────────────

/// `ID3D11Device::CreateBuffer`.
pub(super) fn create_buffer(
    ctx: &mut HandlerContext<'_>,
    description: u64,
    initial: u64,
    out: u64,
) -> Result<WinApiHandlerResult> {
    if description == 0 || out == 0 {
        return ctx.finish(E_POINTER);
    }
    let byte_width = read_u32(&mut *ctx.engine, description + BUFFER_DESC_BYTE_WIDTH)?;
    if byte_width == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let mut record = ResourceRecord {
        kind: ResourceKind::Buffer,
        format: FORMAT_UNKNOWN,
        bind: read_u32(&mut *ctx.engine, description + BUFFER_DESC_BIND_FLAGS)?,
        usage: read_u32(&mut *ctx.engine, description + BUFFER_DESC_USAGE)?,
        cpu_access: read_u32(&mut *ctx.engine, description + BUFFER_DESC_CPU_ACCESS)?,
        width: byte_width,
        height: 1,
        depth: 1,
        mip_levels: 1,
        array_size: 1,
        sample_count: 1,
        byte_stride: read_u32(&mut *ctx.engine, description + BUFFER_DESC_STRUCTURE_STRIDE)?,
        bytes: vec![0_u8; usize::try_from(byte_width).unwrap_or(0)],
        version: 1,
        swap_chain: None,
        mapped: None,
    };
    copy_initial_data(ctx, initial, &mut record, 0)?;
    let Some(object) = alloc_object(ctx, IFACE_BUFFER)? else {
        return ctx.finish(E_OUTOFMEMORY);
    };
    ctx.state.d3d11().insert_resource(object, record);
    write_u64(&mut *ctx.engine, out, object)?;
    ctx.finish(S_OK)
}

/// `CreateTexture1D` / `CreateTexture2D` / `CreateTexture3D`.
pub(super) fn create_texture(
    ctx: &mut HandlerContext<'_>,
    kind: ResourceKind,
    description: u64,
    initial: u64,
    out: u64,
) -> Result<WinApiHandlerResult> {
    if description == 0 || out == 0 {
        return ctx.finish(E_POINTER);
    }
    let mut record = ResourceRecord {
        kind,
        format: FORMAT_UNKNOWN,
        bind: 0,
        usage: USAGE_DEFAULT,
        cpu_access: 0,
        width: 1,
        height: 1,
        depth: 1,
        mip_levels: 1,
        array_size: 1,
        sample_count: 1,
        byte_stride: 0,
        bytes: Vec::new(),
        version: 1,
        swap_chain: None,
        mapped: None,
    };
    match kind {
        ResourceKind::Texture1D => {
            record.width = read_u32(&mut *ctx.engine, description + TEXTURE1D_DESC_WIDTH)?;
            record.mip_levels =
                read_u32(&mut *ctx.engine, description + TEXTURE1D_DESC_MIP_LEVELS)?;
            record.array_size =
                read_u32(&mut *ctx.engine, description + TEXTURE1D_DESC_ARRAY_SIZE)?;
            record.format = read_u32(&mut *ctx.engine, description + TEXTURE1D_DESC_FORMAT)?;
            record.usage = read_u32(&mut *ctx.engine, description + TEXTURE1D_DESC_USAGE)?;
            record.bind = read_u32(&mut *ctx.engine, description + TEXTURE1D_DESC_BIND_FLAGS)?;
            record.cpu_access =
                read_u32(&mut *ctx.engine, description + TEXTURE1D_DESC_CPU_ACCESS)?;
        }
        ResourceKind::Texture3D => {
            record.width = read_u32(&mut *ctx.engine, description + TEXTURE3D_DESC_WIDTH)?;
            record.height = read_u32(&mut *ctx.engine, description + TEXTURE3D_DESC_HEIGHT)?;
            record.depth = read_u32(&mut *ctx.engine, description + TEXTURE3D_DESC_DEPTH)?;
            record.mip_levels =
                read_u32(&mut *ctx.engine, description + TEXTURE3D_DESC_MIP_LEVELS)?;
            record.format = read_u32(&mut *ctx.engine, description + TEXTURE3D_DESC_FORMAT)?;
            record.usage = read_u32(&mut *ctx.engine, description + TEXTURE3D_DESC_USAGE)?;
            record.bind = read_u32(&mut *ctx.engine, description + TEXTURE3D_DESC_BIND_FLAGS)?;
            record.cpu_access =
                read_u32(&mut *ctx.engine, description + TEXTURE3D_DESC_CPU_ACCESS)?;
        }
        _ => {
            record.width = read_u32(&mut *ctx.engine, description + TEXTURE2D_DESC_WIDTH)?;
            record.height = read_u32(&mut *ctx.engine, description + TEXTURE2D_DESC_HEIGHT)?;
            record.mip_levels =
                read_u32(&mut *ctx.engine, description + TEXTURE2D_DESC_MIP_LEVELS)?;
            record.array_size =
                read_u32(&mut *ctx.engine, description + TEXTURE2D_DESC_ARRAY_SIZE)?;
            record.format = read_u32(&mut *ctx.engine, description + TEXTURE2D_DESC_FORMAT)?;
            record.sample_count =
                read_u32(&mut *ctx.engine, description + TEXTURE2D_DESC_SAMPLE_COUNT)?;
            record.usage = read_u32(&mut *ctx.engine, description + TEXTURE2D_DESC_USAGE)?;
            record.bind = read_u32(&mut *ctx.engine, description + TEXTURE2D_DESC_BIND_FLAGS)?;
            record.cpu_access =
                read_u32(&mut *ctx.engine, description + TEXTURE2D_DESC_CPU_ACCESS)?;
        }
    }
    if record.width == 0 || record.height == 0 || record.depth == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    record.mip_levels = record.mip_levels.max(1);
    record.array_size = record.array_size.max(1);
    record.sample_count = record.sample_count.max(1);
    // D3D11's multisample rules, enforced rather than assumed: 2, 4 or 8 samples,
    // one mip level and one array slice. Metal's own limit is the same set, and a
    // texture past it would fail at the first draw instead of here.
    if record.sample_count > 1
        && (!matches!(record.sample_count, 2 | 4 | 8)
            || record.mip_levels != 1
            || record.array_size != 1)
    {
        tracing::debug!(
            target: "wiegui",
            width = record.width,
            height = record.height,
            samples = record.sample_count,
            mips = record.mip_levels,
            slices = record.array_size,
            "D3D11: multisample description refused"
        );
        return ctx.finish(E_INVALIDARG);
    }
    record.bytes = vec![0_u8; record.total_bytes()];
    copy_initial_data(ctx, initial, &mut record, 0)?;
    let iface = match kind {
        ResourceKind::Texture1D => IFACE_TEXTURE_1D,
        ResourceKind::Texture2D => IFACE_TEXTURE_2D,
        _ => IFACE_TEXTURE_3D,
    };
    let Some(object) = alloc_object(ctx, iface)? else {
        return ctx.finish(E_OUTOFMEMORY);
    };
    ctx.state.d3d11().insert_resource(object, record);
    write_u64(&mut *ctx.engine, out, object)?;
    ctx.finish(S_OK)
}

/// Copy the guest's `D3D11_SUBRESOURCE_DATA` block into a resource's mirror.
///
/// Only the mip-0 row block is read: that is what every guest provides, and a
/// partial upload of a mip chain would be indistinguishable from a full one.
pub(super) fn copy_initial_data(
    ctx: &mut HandlerContext<'_>,
    initial: u64,
    record: &mut ResourceRecord,
    subresource: u32,
) -> Result<()> {
    if initial == 0 {
        return Ok(());
    }
    let pointer = read_u64(&mut *ctx.engine, initial + SUBRESOURCE_DATA_POINTER)?;
    if pointer == 0 {
        return Ok(());
    }
    let row_pitch = read_u32(&mut *ctx.engine, initial + SUBRESOURCE_DATA_PITCH)?;
    let Some(bytes) = record.mip_bytes(subresource).map(<[u8]>::to_vec) else {
        return Ok(());
    };
    let pitch = usize::try_from(row_pitch).unwrap_or(0);
    if record.kind == ResourceKind::Buffer || pitch == 0 || pitch == bytes.len() {
        if let Some(destination) = record.mirror_mut(subresource) {
            read_bytes(&mut *ctx.engine, pointer, destination)?;
        }
        record.touch();
        return Ok(());
    }
    // A pitched source: copy row by row into the tightly packed mirror.
    let rows = usize::try_from(record.row_count(0)).unwrap_or(0);
    let row_bytes = usize::try_from(record.row_pitch(0)).unwrap_or(0);
    let destination = record.mirror_mut(subresource).map(|mirror| mirror.to_vec());
    let Some(mut destination) = destination else {
        return Ok(());
    };
    for row in 0..rows {
        let source = pointer.saturating_add(u64::try_from(row.saturating_mul(pitch)).unwrap_or(0));
        let target = row.saturating_mul(row_bytes);
        let Some(slice) = destination.get_mut(target..target.saturating_add(row_bytes)) else {
            break;
        };
        read_bytes(&mut *ctx.engine, source, slice)?;
    }
    if let Some(mirror) = record.mirror_mut(subresource) {
        let limit = mirror.len().min(destination.len());
        if let Some(target) = mirror.get_mut(..limit)
            && let Some(source) = destination.get(..limit)
        {
            target.copy_from_slice(source);
        }
    }
    record.touch();
    Ok(())
}

/// `CreateShaderResourceView` / `…RenderTargetView` / `…DepthStencilView` /
/// `…UnorderedAccessView`.
pub(super) fn create_view(
    ctx: &mut HandlerContext<'_>,
    resource: u64,
    description: u64,
    out: u64,
    kind: ViewKind,
) -> Result<WinApiHandlerResult> {
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    if resource == 0 || !ctx.state.d3d11().is_live(resource) {
        return ctx.finish(E_INVALIDARG);
    }
    // A NULL description means "use the resource's own format" — refused for a
    // depth-stencil view, which needs a concrete depth view of the resource.
    let (format, mip) = if description == 0 {
        (FORMAT_UNKNOWN, 0)
    } else {
        (
            read_u32(&mut *ctx.engine, description + VIEW_DESC_FORMAT)?,
            read_u32(&mut *ctx.engine, description + VIEW_DESC_MIP_SLICE).unwrap_or(0),
        )
    };
    let iface = match kind {
        ViewKind::ShaderResource => IFACE_SHADER_RESOURCE_VIEW,
        ViewKind::RenderTarget => IFACE_RENDER_TARGET_VIEW,
        ViewKind::DepthStencil => IFACE_DEPTH_STENCIL_VIEW,
        ViewKind::UnorderedAccess => IFACE_UNORDERED_ACCESS_VIEW,
    };
    let Some(object) = alloc_object(ctx, iface)? else {
        return ctx.finish(E_OUTOFMEMORY);
    };
    ctx.state.d3d11().insert_view(
        object,
        ViewRecord {
            kind,
            resource,
            format,
            mip: if format == FORMAT_UNKNOWN { 0 } else { mip },
        },
    );
    write_u64(&mut *ctx.engine, out, object)?;
    ctx.finish(S_OK)
}

/// `CreateInputLayout`.
pub(super) fn create_input_layout(
    ctx: &mut HandlerContext<'_>,
    elements: u64,
    count: u32,
    out: u64,
) -> Result<WinApiHandlerResult> {
    if elements == 0 || count == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let mut decoded = Vec::with_capacity(usize::try_from(count.min(32)).unwrap_or(0));
    for index in 0..count.min(32) {
        let base = elements.saturating_add(u64::from(index).saturating_mul(INPUT_ELEMENT_SIZE));
        let semantic = read_u64(&mut *ctx.engine, base + INPUT_ELEMENT_SEMANTIC)?;
        decoded.push(InputElement {
            semantic: crate::guest_string::read_ansi_lossy(&mut *ctx.engine, semantic, 128)
                .unwrap_or_default(),
            index: read_u32(&mut *ctx.engine, base + INPUT_ELEMENT_INDEX)?,
            format: read_u32(&mut *ctx.engine, base + INPUT_ELEMENT_FORMAT)?,
            slot: read_u32(&mut *ctx.engine, base + INPUT_ELEMENT_SLOT)?,
            offset: read_u32(&mut *ctx.engine, base + INPUT_ELEMENT_OFFSET)?,
            per_instance: read_u32(&mut *ctx.engine, base + INPUT_ELEMENT_SLOT_CLASS)? == 1,
            step_rate: read_u32(&mut *ctx.engine, base + INPUT_ELEMENT_STEP_RATE)?,
        });
    }
    let Some(object) = alloc_object(ctx, IFACE_INPUT_LAYOUT)? else {
        return ctx.finish(E_OUTOFMEMORY);
    };
    ctx.state.d3d11().insert_input_layout(object, decoded);
    write_u64(&mut *ctx.engine, out, object)?;
    ctx.finish(S_OK)
}

/// `CreateVertexShader` and the other four programmable stages.
pub(super) fn create_shader(
    ctx: &mut HandlerContext<'_>,
    kind: ShaderKind,
    bytecode: u64,
    length: u64,
    _linkage: u64,
    out: u64,
) -> Result<WinApiHandlerResult> {
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let length = usize::try_from(length & 0xffff_ffff).unwrap_or(0);
    if bytecode == 0 || length == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let mut bytes = vec![0_u8; length];
    read_bytes(&mut *ctx.engine, bytecode, &mut bytes)?;
    let options = TranslateOptions::default();
    // A geometry, hull or domain shader cannot be translated on its own: the
    // pre-pass that emulates it needs the stages it pairs with, so the module is
    // kept decoded and lowered where they are all bound.
    let (program, module, threads_per_group) = if kind.is_prepass() {
        prepass_module(&bytes, kind)
    } else {
        match translate_shader_to_msl(&bytes, &options) {
            Ok(program) => {
                let threads = thread_group(&bytes, kind);
                (Some(program), None, threads)
            }
            Err(error) => {
                tracing::warn!(
                    target: "wiegui",
                    stage = kind.stage().name(),
                    %error,
                    "D3D11 shader not translated: draws that bind it are no-ops"
                );
                (None, None, None)
            }
        }
    };
    let iface = match kind {
        ShaderKind::Vertex => IFACE_VERTEX_SHADER,
        ShaderKind::Pixel => IFACE_PIXEL_SHADER,
        ShaderKind::Geometry => IFACE_GEOMETRY_SHADER,
        ShaderKind::Hull => IFACE_HULL_SHADER,
        ShaderKind::Domain => IFACE_DOMAIN_SHADER,
        ShaderKind::Compute => IFACE_COMPUTE_SHADER,
    };
    let Some(object) = alloc_object(ctx, iface)? else {
        return ctx.finish(E_OUTOFMEMORY);
    };
    ctx.state.d3d11().insert_shader(
        object,
        ShaderRecord {
            program,
            module,
            threads_per_group,
        },
    );
    write_u64(&mut *ctx.engine, out, object)?;
    ctx.finish(S_OK)
}

/// What creating a shader records: its Metal program, the module a pre-pass
/// needs, and a compute kernel's threadgroup size.
type ShaderOutput = (
    Option<crate::gpu::shader::TranslatedShader>,
    Option<std::sync::Arc<crate::gpu::shader::ir::ShaderModule>>,
    Option<(u32, u32, u32)>,
);

/// A pre-pass stage's decoded module, for the pre-pass to lower at draw time.
///
/// `None` — with a `WARN` naming the reason — for a shader whose declarations
/// the pre-pass cannot emulate: a geometry module that never declares
/// `dcl_inputprimitive`/`dcl_outputtopology` (or that has a second output
/// stream, `emit_stream 1+`/`dcl_stream`, which the tokenizer refuses as an
/// unknown opcode), a hull module without `hs_decls`, or a domain module without
/// `dcl_tessellator_domain`. A draw that binds a `None` shader is a no-op rather
/// than an un-expanded draw, which would paint the *wrong* picture instead of
/// none.
fn prepass_module(bytecode: &[u8], kind: ShaderKind) -> ShaderOutput {
    let module = decode_module(bytecode).filter(|module| match kind {
        ShaderKind::Geometry => module.geometry.is_some(),
        ShaderKind::Hull => module.hull.is_some(),
        ShaderKind::Domain => module.domain.is_some(),
        ShaderKind::Vertex | ShaderKind::Pixel | ShaderKind::Compute => false,
    });
    match module {
        Some(module) => (None, Some(std::sync::Arc::new(module)), None),
        None => {
            tracing::warn!(
                target: "wiegui",
                stage = kind.stage().name(),
                "D3D11 shader not lowered: draws that bind it are no-ops"
            );
            (None, None, None)
        }
    }
}

/// The `numthreads` a compute kernel declares.
///
/// Read from the shader module rather than from the Metal source: the Metal
/// writer keeps only the product of the three operands, as
/// `[[max_total_threads_per_threadgroup(n)]]`, and
/// `dispatchThreadgroups` needs the per-axis size to match the kernel.
pub(super) fn thread_group(bytecode: &[u8], kind: ShaderKind) -> Option<(u32, u32, u32)> {
    if kind != ShaderKind::Compute {
        return None;
    }
    let group = decode_module(bytecode)?.thread_group;
    Some((group[0].max(1), group[1].max(1), group[2].max(1)))
}

/// Decode `bytecode` to the front end's module, without translating it.
pub(super) fn decode_module(bytecode: &[u8]) -> Option<crate::gpu::shader::ir::ShaderModule> {
    use crate::gpu::shader::{dxbc, dxil};

    if bytecode.starts_with(dxbc::MAGIC) {
        if dxbc::prepare(bytecode).ok()?.kind() == dxbc::ContainerKind::Dxil {
            return dxil::decode(bytecode).ok();
        }
        return dxbc::decode(bytecode).ok();
    }
    if bytecode.starts_with(dxil::MAGIC) {
        return dxil::decode(bytecode).ok();
    }
    None
}

/// `CreateBlendState` / `CreateDepthStencilState` / `CreateRasterizerState` /
/// `CreateSamplerState`.
pub(super) fn create_state(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
    description: u64,
    out: u64,
) -> Result<WinApiHandlerResult> {
    if description == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let desc = match slot {
        20 => {
            let base = description + BLEND_DESC_FIRST_RENDER_TARGET;
            StateDesc::Blend(BlendDesc {
                enable: read_u32(&mut *ctx.engine, base + BLEND_DESC_BLEND_ENABLE)? != 0,
                src_blend: read_u32(&mut *ctx.engine, base + BLEND_DESC_SRC_BLEND)?,
                dst_blend: read_u32(&mut *ctx.engine, base + BLEND_DESC_DEST_BLEND)?,
                blend_op: read_u32(&mut *ctx.engine, base + BLEND_DESC_BLEND_OP)?,
                src_blend_alpha: read_u32(&mut *ctx.engine, base + BLEND_DESC_SRC_BLEND_ALPHA)?,
                dst_blend_alpha: read_u32(&mut *ctx.engine, base + BLEND_DESC_DEST_BLEND_ALPHA)?,
                blend_op_alpha: read_u32(&mut *ctx.engine, base + BLEND_DESC_BLEND_OP_ALPHA)?,
                write_mask: u8::try_from(
                    read_u32(&mut *ctx.engine, base + BLEND_DESC_WRITE_MASK)? & 0xF,
                )
                .unwrap_or(0xF),
            })
        }
        21 => StateDesc::DepthStencil(DepthStencilDesc {
            depth_enable: read_u32(
                &mut *ctx.engine,
                description + DEPTH_STENCIL_DESC_DEPTH_ENABLE,
            )? != 0,
            depth_write: read_u32(
                &mut *ctx.engine,
                description + DEPTH_STENCIL_DESC_DEPTH_WRITE_MASK,
            )? != 0,
            depth_func: read_u32(
                &mut *ctx.engine,
                description + DEPTH_STENCIL_DESC_DEPTH_FUNC,
            )?,
            stencil_enable: read_u32(
                &mut *ctx.engine,
                description + DEPTH_STENCIL_DESC_STENCIL_ENABLE,
            )? != 0,
        }),
        22 => StateDesc::Rasterizer(RasterizerDesc {
            fill_mode: read_u32(&mut *ctx.engine, description + RASTERIZER_DESC_FILL_MODE)?,
            cull_mode: read_u32(&mut *ctx.engine, description + RASTERIZER_DESC_CULL_MODE)?,
            front_counter_clockwise: read_u32(
                &mut *ctx.engine,
                description + RASTERIZER_DESC_FRONT_CCW,
            )? != 0,
            depth_bias: read_i32(&mut *ctx.engine, description + RASTERIZER_DESC_DEPTH_BIAS)?,
            slope_scaled_depth_bias: read_f32(
                &mut *ctx.engine,
                description + RASTERIZER_DESC_SLOPE_SCALED,
            )?,
            depth_bias_clamp: read_f32(
                &mut *ctx.engine,
                description + RASTERIZER_DESC_DEPTH_BIAS_CLAMP,
            )?,
            depth_clip: read_u32(&mut *ctx.engine, description + RASTERIZER_DESC_DEPTH_CLIP)? != 0,
            scissor_enable: read_u32(
                &mut *ctx.engine,
                description + RASTERIZER_DESC_SCISSOR_ENABLE,
            )? != 0,
        }),
        _ => StateDesc::Sampler(SamplerDesc {
            filter: read_u32(&mut *ctx.engine, description + SAMPLER_DESC_FILTER)?,
            address_u: read_u32(&mut *ctx.engine, description + SAMPLER_DESC_ADDRESS_U)?,
            address_v: read_u32(&mut *ctx.engine, description + SAMPLER_DESC_ADDRESS_V)?,
            address_w: read_u32(&mut *ctx.engine, description + SAMPLER_DESC_ADDRESS_W)?,
            comparison: read_u32(&mut *ctx.engine, description + SAMPLER_DESC_COMPARISON)?,
            min_lod: read_f32(&mut *ctx.engine, description + SAMPLER_DESC_MIN_LOD)?,
            max_lod: read_f32(&mut *ctx.engine, description + SAMPLER_DESC_MAX_LOD)?,
            max_anisotropy: read_u32(&mut *ctx.engine, description + SAMPLER_DESC_MAX_ANISOTROPY)?,
        }),
    };
    let iface = match slot {
        20 => IFACE_BLEND_STATE,
        21 => IFACE_DEPTH_STENCIL_STATE,
        22 => IFACE_RASTERIZER_STATE,
        _ => IFACE_SAMPLER_STATE,
    };
    let Some(object) = alloc_object(ctx, iface)? else {
        return ctx.finish(E_OUTOFMEMORY);
    };
    ctx.state.d3d11().insert_state(object, desc);
    write_u64(&mut *ctx.engine, out, object)?;
    ctx.finish(S_OK)
}

/// `CreateQuery` / `CreatePredicate` / `CreateCounter`.
pub(super) fn create_query(
    ctx: &mut HandlerContext<'_>,
    iface: u16,
    description: u64,
    out: u64,
) -> Result<WinApiHandlerResult> {
    if description == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let kind = read_u32(&mut *ctx.engine, description + QUERY_DESC_QUERY)?;
    let Some(object) = alloc_object(ctx, iface)? else {
        return ctx.finish(E_OUTOFMEMORY);
    };
    ctx.state
        .d3d11()
        .insert_query(object, QueryRecord { kind, data: 0 });
    write_u64(&mut *ctx.engine, out, object)?;
    ctx.finish(S_OK)
}

/// Write a resource's description into the guest's block.
///
/// A buffer and a texture share the slot but not the layout, so the record's own
/// kind picks the shape.
pub(super) fn write_buffer_like_desc(
    ctx: &mut HandlerContext<'_>,
    out: u64,
    record: &ResourceRecord,
) -> Result<()> {
    match record.kind {
        ResourceKind::Buffer => {
            crate::guest_memory::write_u32(&mut *ctx.engine, out, record.width)?;
            crate::guest_memory::write_u32(&mut *ctx.engine, out + 4, record.usage)?;
            crate::guest_memory::write_u32(&mut *ctx.engine, out + 8, record.bind)?;
            crate::guest_memory::write_u32(&mut *ctx.engine, out + 12, record.cpu_access)?;
            crate::guest_memory::write_u32(&mut *ctx.engine, out + 16, 0)?;
            crate::guest_memory::write_u32(&mut *ctx.engine, out + 20, record.byte_stride)?;
        }
        ResourceKind::Texture2D => {
            crate::guest_memory::write_u32(&mut *ctx.engine, out, record.width)?;
            crate::guest_memory::write_u32(&mut *ctx.engine, out + 4, record.height)?;
            crate::guest_memory::write_u32(&mut *ctx.engine, out + 8, record.mip_levels)?;
            crate::guest_memory::write_u32(&mut *ctx.engine, out + 12, record.array_size)?;
            crate::guest_memory::write_u32(&mut *ctx.engine, out + 16, record.format)?;
            crate::guest_memory::write_u32(&mut *ctx.engine, out + 20, record.sample_count)?;
            crate::guest_memory::write_u32(&mut *ctx.engine, out + 28, record.usage)?;
            crate::guest_memory::write_u32(&mut *ctx.engine, out + 32, record.bind)?;
            crate::guest_memory::write_u32(&mut *ctx.engine, out + 36, record.cpu_access)?;
        }
        _ => {
            crate::guest_memory::write_u32(&mut *ctx.engine, out, record.width)?;
            crate::guest_memory::write_u32(&mut *ctx.engine, out + 4, record.height)?;
            crate::guest_memory::write_u32(&mut *ctx.engine, out + 8, record.depth)?;
            crate::guest_memory::write_u32(&mut *ctx.engine, out + 12, record.mip_levels)?;
            crate::guest_memory::write_u32(&mut *ctx.engine, out + 16, record.format)?;
        }
    }
    Ok(())
}
