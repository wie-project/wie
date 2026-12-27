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

use safe_metal::blit::TextureRegion;

use super::state::{
    BlendDesc, DepthStencilDesc, InputElement, MAX_RENDER_TARGETS, QueryRecord, RasterizerDesc,
    ResourceKind, ResourceRecord, SamplerDesc, ShaderKind, ShaderRecord, StateDesc, StencilFace,
    TargetBlend, ViewKind, ViewRecord, ViewShape,
};
use super::{
    E_INVALIDARG, E_OUTOFMEMORY, E_POINTER, FORMAT_UNKNOWN, IFACE_BLEND_STATE, IFACE_BUFFER,
    IFACE_COMPUTE_SHADER, IFACE_DEPTH_STENCIL_STATE, IFACE_DEPTH_STENCIL_VIEW, IFACE_DOMAIN_SHADER,
    IFACE_GEOMETRY_SHADER, IFACE_HULL_SHADER, IFACE_INPUT_LAYOUT, IFACE_PIXEL_SHADER,
    IFACE_RASTERIZER_STATE, IFACE_RENDER_TARGET_VIEW, IFACE_SAMPLER_STATE,
    IFACE_SHADER_RESOURCE_VIEW, IFACE_TEXTURE_1D, IFACE_TEXTURE_2D, IFACE_TEXTURE_3D,
    IFACE_UNORDERED_ACCESS_VIEW, IFACE_VERTEX_SHADER, S_OK, alloc_object,
};
use crate::gpu::shader::{TranslateOptions, translate_shader_to_msl};
use crate::guest_memory::{read_bytes, read_u32, read_u64, write_u64};
use crate::{HandlerContext, WinApiHandlerResult};

/// `N` consecutive `UINT`s: every D3D11 description is a run of 32-bit fields,
/// so each factory names them by destructuring, in `d3d11.h` order.
fn read_words<const N: usize>(ctx: &mut HandlerContext<'_>, address: u64) -> Result<[u32; N]> {
    let mut words = [0_u32; N];
    for (word, offset) in words.iter_mut().zip((0_u64..).step_by(4)) {
        *word = read_u32(&mut *ctx.engine, address.saturating_add(offset))?;
    }
    Ok(words)
}

/// `words` as the bytes a `GetDesc` hands back.
fn description_bytes(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_le_bytes()).collect()
}

/// The largest texture edge a feature level 11 device creates.
const MAX_TEXTURE_EDGE: u32 = 16384;

/// `D3D11_RESOURCE_MISC_TEXTURECUBE`.
const MISC_TEXTURE_CUBE: u32 = 0x4;

/// `D3D11_APPEND_ALIGNED_ELEMENT`.
const APPEND_ALIGNED: u32 = u32::MAX;

/// Record who created `object` and hand it to the guest: every factory's tail.
fn finish_create(
    ctx: &mut HandlerContext<'_>,
    object: u64,
    out: u64,
) -> Result<WinApiHandlerResult> {
    let device = ctx.engine.read_rcx()?;
    ctx.state.d3d11().alias_device(object, device);
    write_u64(&mut *ctx.engine, out, object)?;
    ctx.finish(S_OK)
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
    let [width, usage, bind, cpu_access, misc, byte_stride] = read_words(ctx, description)?;
    if width == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let mut record = ResourceRecord {
        bind,
        usage,
        cpu_access,
        width,
        byte_stride,
        misc,
        ..ResourceRecord::new(ResourceKind::Buffer)
    };
    record.ensure_mirror();
    copy_initial_data(ctx, initial, &mut record)?;
    let Some(object) = alloc_object(ctx, IFACE_BUFFER)? else {
        return ctx.finish(E_OUTOFMEMORY);
    };
    ctx.state.d3d11().insert_resource(object, record);
    finish_create(ctx, object, out)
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
    let base = ResourceRecord::new(kind);
    let mut record = match kind {
        ResourceKind::Texture1D => {
            let [
                width,
                mip_levels,
                array_size,
                format,
                usage,
                bind,
                cpu_access,
                misc,
            ] = read_words(ctx, description)?;
            ResourceRecord {
                width,
                mip_levels,
                array_size,
                format,
                usage,
                bind,
                cpu_access,
                misc,
                ..base
            }
        }
        ResourceKind::Texture3D => {
            let [
                width,
                height,
                depth,
                mip_levels,
                format,
                usage,
                bind,
                cpu_access,
                misc,
            ] = read_words(ctx, description)?;
            ResourceRecord {
                width,
                height,
                depth,
                mip_levels,
                format,
                usage,
                bind,
                cpu_access,
                misc,
                ..base
            }
        }
        _ => {
            let [
                width,
                height,
                mip_levels,
                array_size,
                format,
                sample_count,
                _quality,
                usage,
                bind,
                cpu_access,
                misc,
            ] = read_words(ctx, description)?;
            ResourceRecord {
                width,
                height,
                mip_levels,
                array_size,
                format,
                sample_count,
                usage,
                bind,
                cpu_access,
                misc,
                ..base
            }
        }
    };
    let edge = record.width.max(record.height).max(record.depth);
    if record.width == 0
        || record.height == 0
        || record.depth == 0
        || edge > MAX_TEXTURE_EDGE
        || ResourceRecord::bytes_per_pixel(record.format).is_none()
    {
        tracing::debug!(
            target: "wiegui",
            width = record.width,
            height = record.height,
            format = record.format,
            "D3D11: texture description refused"
        );
        return ctx.finish(E_INVALIDARG);
    }
    record.array_size = record.array_size.max(1);
    record.sample_count = record.sample_count.max(1);
    // Zero levels asks for the whole chain; a multisample texture's is one.
    let chain = if record.sample_count > 1 {
        1
    } else {
        u32::BITS - edge.leading_zeros()
    };
    if record.mip_levels > chain {
        return ctx.finish(E_INVALIDARG);
    }
    if record.mip_levels == 0 {
        record.mip_levels = chain;
    }
    // Metal's own limits: 2, 4 or 8 samples and, in `safe-metal`, one array
    // slice. A texture past them would fail at the first draw instead of here.
    if record.sample_count > 1
        && (!matches!(record.sample_count, 2 | 4 | 8) || record.array_size != 1)
    {
        tracing::debug!(
            target: "wiegui",
            width = record.width,
            height = record.height,
            samples = record.sample_count,
            slices = record.array_size,
            "D3D11: multisample description refused"
        );
        return ctx.finish(E_INVALIDARG);
    }
    record.ensure_mirror();
    copy_initial_data(ctx, initial, &mut record)?;
    let iface = match kind {
        ResourceKind::Texture1D => IFACE_TEXTURE_1D,
        ResourceKind::Texture2D => IFACE_TEXTURE_2D,
        _ => IFACE_TEXTURE_3D,
    };
    let Some(object) = alloc_object(ctx, iface)? else {
        return ctx.finish(E_OUTOFMEMORY);
    };
    ctx.state.d3d11().insert_resource(object, record);
    finish_create(ctx, object, out)
}

/// Copy the guest's `D3D11_SUBRESOURCE_DATA` array, one 16-byte
/// `{ pSysMem, SysMemPitch, SysMemSlicePitch }` per subresource, into a new
/// resource's mirror.
fn copy_initial_data(
    ctx: &mut HandlerContext<'_>,
    initial: u64,
    record: &mut ResourceRecord,
) -> Result<()> {
    if initial == 0 {
        return Ok(());
    }
    for sub in 0..record.mip_levels.saturating_mul(record.array_size) {
        let entry = initial.saturating_add(u64::from(sub).saturating_mul(16));
        let data = read_u64(&mut *ctx.engine, entry)?;
        let [row, plane] = read_words(ctx, entry.saturating_add(8))?;
        let Some(region) = record.region(sub, None).filter(|_| data != 0) else {
            continue;
        };
        let texels = read_texels(ctx, record, &region, data, (row, plane))?;
        record.write_region(&region, &texels);
    }
    Ok(())
}

/// Read `region`'s texels from guest memory, whose rows and depth planes lie
/// `pitches` bytes apart, into tightly packed ones.
pub(super) fn read_texels(
    ctx: &mut HandlerContext<'_>,
    record: &ResourceRecord,
    region: &TextureRegion,
    data: u64,
    pitches: (u32, u32),
) -> Result<Vec<u8>> {
    let mut texels = vec![0_u8; record.region_len(region)];
    let (row, plane) = record.region_pitches(region);
    if (pitches.0 == row || plane == row) && (pitches.1 == plane || region.size[2] == 1) {
        read_bytes(&mut *ctx.engine, data, &mut texels)?;
        return Ok(texels);
    }
    let rows = u64::from(record.rows(region.size[1])).max(1);
    // A pitch below one row can only be a caller that left it out.
    let row_pitch = u64::from(pitches.0.max(row));
    let plane_pitch = u64::from(pitches.1).max(row_pitch.saturating_mul(rows));
    let length = usize::try_from(row).unwrap_or(0).max(1);
    for (line, target) in (0_u64..).zip(texels.chunks_mut(length)) {
        let offset = (line / rows)
            .saturating_mul(plane_pitch)
            .saturating_add((line % rows).saturating_mul(row_pitch));
        read_bytes(&mut *ctx.engine, data.saturating_add(offset), target)?;
    }
    Ok(texels)
}

// ── Views ───────────────────────────────────────────────────────────────

/// The part of a resource a view description names.
struct ViewRange {
    shape: ViewShape,
    /// First mip and mip count; the count may run past the last mip.
    mips: (u32, u32),
    /// First slice (depth plane, or buffer element) and count, likewise.
    slices: (u32, u32),
}

/// Decode the `ViewDimension` and union of a `D3D11_*_VIEW_DESC`.
///
/// Each family numbers its dimensions itself: `D3D11_SRV_DIMENSION` puts
/// `TEXTURE2D` at 4, `D3D11_DSV_DIMENSION` at 3.
fn view_range(kind: ViewKind, dimension: u32, fields: [u32; 4]) -> Option<ViewRange> {
    const ALL: (u32, u32) = (0, u32::MAX);
    let [first, second, third, fourth] = fields;
    let (shape, mips, slices) = match (kind, dimension) {
        (ViewKind::ShaderResource, 1 | 11) => (ViewShape::Buffer, ALL, (first, second)),
        (ViewKind::ShaderResource, 2) => (ViewShape::D1, (first, second), (0, 1)),
        (ViewKind::ShaderResource, 3) => (ViewShape::D1Array, (first, second), (third, fourth)),
        (ViewKind::ShaderResource, 4) => (ViewShape::D2, (first, second), (0, 1)),
        (ViewKind::ShaderResource, 5) => (ViewShape::D2Array, (first, second), (third, fourth)),
        (ViewKind::ShaderResource, 6 | 7) => (ViewShape::D2Multisample, ALL, (0, 1)),
        (ViewKind::ShaderResource, 8) => (ViewShape::D3, (first, second), ALL),
        (ViewKind::ShaderResource, 9) => (ViewShape::Cube, (first, second), (0, 6)),
        (ViewKind::ShaderResource, 10) => (
            ViewShape::CubeArray,
            (first, second),
            (third, fourth.saturating_mul(6)),
        ),
        // A depth view has `Flags` where the others have the mip.
        (ViewKind::DepthStencil, 1) => (ViewShape::D1, (second, 1), (0, 1)),
        (ViewKind::DepthStencil, 2) => (ViewShape::D1Array, (second, 1), (third, fourth)),
        (ViewKind::DepthStencil, 3) => (ViewShape::D2, (second, 1), (0, 1)),
        (ViewKind::DepthStencil, 4) => (ViewShape::D2Array, (second, 1), (third, fourth)),
        (ViewKind::DepthStencil, 5 | 6) => (ViewShape::D2Multisample, ALL, (0, 1)),
        // Render targets and unordered access agree, but for the multisample
        // dimensions only the former has.
        (ViewKind::RenderTarget | ViewKind::UnorderedAccess, 1) => {
            (ViewShape::Buffer, ALL, (first, second))
        }
        (ViewKind::RenderTarget | ViewKind::UnorderedAccess, 2) => {
            (ViewShape::D1, (first, 1), (0, 1))
        }
        (ViewKind::RenderTarget | ViewKind::UnorderedAccess, 3) => {
            (ViewShape::D1Array, (first, 1), (second, third))
        }
        (ViewKind::RenderTarget | ViewKind::UnorderedAccess, 4) => {
            (ViewShape::D2, (first, 1), (0, 1))
        }
        (ViewKind::RenderTarget | ViewKind::UnorderedAccess, 5) => {
            (ViewShape::D2Array, (first, 1), (second, third))
        }
        (ViewKind::RenderTarget, 6 | 7) => (ViewShape::D2Multisample, ALL, (0, 1)),
        (ViewKind::RenderTarget | ViewKind::UnorderedAccess, 8) => {
            (ViewShape::D3, (first, 1), (second, third))
        }
        _ => return None,
    };
    Some(ViewRange {
        shape,
        mips,
        slices,
    })
}

/// What a NULL description means: the whole resource, or its first mip for a
/// view that is written through.
fn default_range(kind: ViewKind, resource: &ResourceRecord) -> ViewRange {
    let shape = match resource.kind {
        ResourceKind::Buffer => ViewShape::Buffer,
        ResourceKind::Texture1D if resource.array_size > 1 => ViewShape::D1Array,
        ResourceKind::Texture1D => ViewShape::D1,
        ResourceKind::Texture3D => ViewShape::D3,
        ResourceKind::Texture2D if resource.samples() > 1 => ViewShape::D2Multisample,
        ResourceKind::Texture2D
            if kind == ViewKind::ShaderResource && resource.misc & MISC_TEXTURE_CUBE != 0 =>
        {
            if resource.array_size > 6 {
                ViewShape::CubeArray
            } else {
                ViewShape::Cube
            }
        }
        ResourceKind::Texture2D if resource.array_size > 1 => ViewShape::D2Array,
        ResourceKind::Texture2D => ViewShape::D2,
    };
    let mips = if kind == ViewKind::ShaderResource {
        u32::MAX
    } else {
        1
    };
    ViewRange {
        shape,
        mips: (0, mips),
        slices: (0, u32::MAX),
    }
}

/// The description `GetDesc` reports for a view created without one.
fn default_description(kind: ViewKind, record: &ViewRecord) -> Vec<u8> {
    let (mips, slices) = (record.mip_count, record.slice_count);
    let words = match (kind, record.shape) {
        (ViewKind::ShaderResource, shape) => {
            let dimension = match shape {
                ViewShape::Buffer => 1,
                ViewShape::D1 => 2,
                ViewShape::D1Array => 3,
                ViewShape::D2 => 4,
                ViewShape::D2Array => 5,
                ViewShape::D2Multisample => 6,
                ViewShape::D3 => 8,
                ViewShape::Cube => 9,
                ViewShape::CubeArray => 10,
            };
            let count = if shape == ViewShape::CubeArray {
                slices / 6
            } else {
                slices
            };
            match shape {
                ViewShape::Buffer => vec![record.format, dimension, 0, slices, 0, 0],
                _ => vec![record.format, dimension, 0, mips, 0, count],
            }
        }
        (ViewKind::DepthStencil, shape) => {
            let dimension = match shape {
                ViewShape::D1 => 1,
                ViewShape::D1Array => 2,
                ViewShape::D2Array => 4,
                ViewShape::D2Multisample => 5,
                _ => 3,
            };
            vec![record.format, dimension, 0, 0, 0, slices]
        }
        (ViewKind::RenderTarget | ViewKind::UnorderedAccess, shape) => {
            let dimension = match shape {
                ViewShape::Buffer => 1,
                ViewShape::D1 => 2,
                ViewShape::D1Array => 3,
                ViewShape::D2Array => 5,
                ViewShape::D2Multisample => 6,
                ViewShape::D3 => 8,
                _ => 4,
            };
            match shape {
                ViewShape::Buffer => vec![record.format, dimension, 0, slices, 0],
                _ => vec![record.format, dimension, 0, 0, slices],
            }
        }
    };
    description_bytes(&words)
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
    let words = if description == 0 {
        None
    } else if matches!(kind, ViewKind::ShaderResource | ViewKind::DepthStencil) {
        Some(read_words::<6>(ctx, description)?)
    } else {
        // The other two end one field earlier.
        let [format, dimension, first, second, third] = read_words(ctx, description)?;
        Some([format, dimension, first, second, third, 0])
    };
    let Some(owner) = ctx.state.d3d11().resource(resource) else {
        return ctx.finish(E_INVALIDARG);
    };
    let range = match words {
        None => Some(default_range(kind, owner)),
        Some([_, dimension, fields @ ..]) => view_range(kind, dimension, fields),
    };
    let Some(range) = range else {
        return ctx.finish(E_INVALIDARG);
    };
    // Buffer elements and depth planes are counted where slices are.
    let slices = match owner.kind {
        ResourceKind::Buffer => owner.width,
        ResourceKind::Texture3D => owner.mip_extent(range.mips.0)[2],
        _ => owner.array_size,
    };
    let mip_count = range
        .mips
        .1
        .min(owner.mip_levels.saturating_sub(range.mips.0));
    let slice_count = range.slices.1.min(slices.saturating_sub(range.slices.0));
    if mip_count == 0 || slice_count == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let record = ViewRecord {
        kind,
        resource,
        format: words
            .map(|words| words[0])
            .filter(|format| *format != FORMAT_UNKNOWN)
            .unwrap_or(owner.format),
        mip: range.mips.0,
        mip_count,
        slice: range.slices.0,
        slice_count,
        shape: range.shape,
    };
    let described = words.map_or_else(
        || default_description(kind, &record),
        |mut words| {
            words[0] = record.format;
            // What `GetDesc` writes must stop where the guest's struct does.
            let fields = if matches!(kind, ViewKind::ShaderResource | ViewKind::DepthStencil) {
                6
            } else {
                5
            };
            description_bytes(words.get(..fields).unwrap_or(&words))
        },
    );
    let iface = match kind {
        ViewKind::ShaderResource => IFACE_SHADER_RESOURCE_VIEW,
        ViewKind::RenderTarget => IFACE_RENDER_TARGET_VIEW,
        ViewKind::DepthStencil => IFACE_DEPTH_STENCIL_VIEW,
        ViewKind::UnorderedAccess => IFACE_UNORDERED_ACCESS_VIEW,
    };
    let Some(object) = alloc_object(ctx, iface)? else {
        return ctx.finish(E_OUTOFMEMORY);
    };
    let state = ctx.state.d3d11();
    state.insert_view(object, record);
    state.describe(object, described);
    finish_create(ctx, object, out)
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
    let mut decoded: Vec<InputElement> = Vec::new();
    // Where the next `D3D11_APPEND_ALIGNED_ELEMENT` of each slot goes.
    let mut ends: Vec<(u32, u32)> = Vec::new();
    for position in 0..count.min(32) {
        // `D3D11_INPUT_ELEMENT_DESC`: the semantic pointer, then six fields.
        let base = elements.saturating_add(u64::from(position).saturating_mul(32));
        let semantic = read_u64(&mut *ctx.engine, base)?;
        let [index, format, slot, declared, class, step_rate] =
            read_words(ctx, base.saturating_add(8))?;
        let size = ResourceRecord::bytes_per_pixel(format).unwrap_or(4);
        let end = ends.iter().find(|(entry, _)| *entry == slot);
        let offset = if declared == APPEND_ALIGNED {
            end.map_or(0, |(_, end)| *end)
                .next_multiple_of(size.clamp(1, 4))
        } else {
            declared
        };
        ends.retain(|(entry, _)| *entry != slot);
        ends.push((slot, offset.saturating_add(size)));
        decoded.push(InputElement {
            semantic: crate::guest_string::read_ansi_lossy(&mut *ctx.engine, semantic, 128)
                .unwrap_or_default(),
            index,
            format,
            slot,
            offset,
            per_instance: class == 1,
            step_rate,
        });
    }
    let Some(object) = alloc_object(ctx, IFACE_INPUT_LAYOUT)? else {
        return ctx.finish(E_OUTOFMEMORY);
    };
    ctx.state.d3d11().insert_input_layout(object, decoded);
    finish_create(ctx, object, out)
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
    // A geometry, hull or domain shader cannot be translated on its own: the
    // pre-pass that emulates it needs the stages it pairs with, so the module is
    // kept decoded and lowered where they are all bound.
    let (program, module, threads_per_group) = if kind.is_prepass() {
        prepass_module(&bytes, kind)
    } else {
        match translated(&bytes) {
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
    finish_create(ctx, object, out)
}

/// The Metal program of `bytecode`.
///
/// Kept for the process: Qt opens a device per window, and each one brings the
/// same shaders again. A menu must not wait for that.
fn translated(
    bytecode: &[u8],
) -> std::result::Result<
    std::sync::Arc<crate::gpu::shader::TranslatedShader>,
    crate::gpu::shader::ShaderError,
> {
    use std::collections::HashMap;
    use std::sync::{Arc, LazyLock, Mutex, PoisonError};
    type Programs = HashMap<Vec<u8>, Arc<crate::gpu::shader::TranslatedShader>>;
    static PROGRAMS: LazyLock<Mutex<Programs>> = LazyLock::new(Mutex::default);
    let known = PROGRAMS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(bytecode)
        .cloned();
    if let Some(program) = known {
        return Ok(program);
    }
    let program = Arc::new(translate_shader_to_msl(
        bytecode,
        &TranslateOptions::default(),
    )?);
    crate::gpu::libraries::prepare(&program.msl_source);
    PROGRAMS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(bytecode.to_vec(), Arc::clone(&program));
    Ok(program)
}

/// What creating a shader records: its Metal program, the module a pre-pass
/// needs, and a compute kernel's threadgroup size.
type ShaderOutput = (
    Option<std::sync::Arc<crate::gpu::shader::TranslatedShader>>,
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
/// `CreateSamplerState`, and the first and third as Direct3D 11.1 has them.
// shortcut: the 11.1 objects have no `GetDesc1`, add it when a program calls it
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
    let (desc, described) = match slot {
        20 => {
            let words = read_words::<66>(ctx, description)?;
            (
                StateDesc::Blend(blend_desc(&words)),
                description_bytes(&words),
            )
        }
        45 => {
            let Some(words) = base_blend_desc(&read_words::<82>(ctx, description)?) else {
                return ctx.finish(E_INVALIDARG);
            };
            (
                StateDesc::Blend(blend_desc(&words)),
                description_bytes(&words),
            )
        }
        21 => {
            let words = read_words::<13>(ctx, description)?;
            (
                StateDesc::DepthStencil(depth_stencil_desc(words)),
                description_bytes(&words),
            )
        }
        // `D3D11_RASTERIZER_DESC1` only adds `ForcedSampleCount` at the end.
        22 | 46 => {
            let words = read_words::<10>(ctx, description)?;
            let [
                fill_mode,
                cull_mode,
                winding,
                bias,
                clamp,
                slope,
                clip,
                scissor,
                ..,
            ] = words;
            (
                StateDesc::Rasterizer(RasterizerDesc {
                    fill_mode,
                    cull_mode,
                    front_counter_clockwise: winding != 0,
                    depth_bias: bias.cast_signed(),
                    slope_scaled_depth_bias: f32::from_bits(slope),
                    depth_bias_clamp: f32::from_bits(clamp),
                    depth_clip: clip != 0,
                    scissor_enable: scissor != 0,
                }),
                description_bytes(&words),
            )
        }
        _ => {
            let words = read_words::<13>(ctx, description)?;
            let [
                filter,
                address_u,
                address_v,
                address_w,
                _lod_bias,
                max_anisotropy,
                comparison,
                red,
                green,
                blue,
                alpha,
                min_lod,
                max_lod,
            ] = words;
            (
                StateDesc::Sampler(SamplerDesc {
                    filter,
                    address_u,
                    address_v,
                    address_w,
                    comparison,
                    min_lod: f32::from_bits(min_lod),
                    max_lod: f32::from_bits(max_lod),
                    max_anisotropy,
                    border_color: [red, green, blue, alpha].map(f32::from_bits),
                }),
                description_bytes(&words),
            )
        }
    };
    let iface = match slot {
        20 | 45 => IFACE_BLEND_STATE,
        21 => IFACE_DEPTH_STENCIL_STATE,
        22 | 46 => IFACE_RASTERIZER_STATE,
        _ => IFACE_SAMPLER_STATE,
    };
    let Some(object) = alloc_object(ctx, iface)? else {
        return ctx.finish(E_OUTOFMEMORY);
    };
    let state = ctx.state.d3d11();
    state.insert_state(object, desc);
    state.describe(object, described);
    finish_create(ctx, object, out)
}

/// A `D3D11_BLEND_DESC1` without the logic operation of its targets. `None` if
/// one is asked for: `OutputMergerLogicOp` says there are none.
fn base_blend_desc(words: &[u32; 82]) -> Option<[u32; 66]> {
    let [alpha_to_coverage, independent, entries @ ..] = words;
    let mut base = [0; 66];
    let [base_alpha, base_independent, targets @ ..] = &mut base;
    (*base_alpha, *base_independent) = (*alpha_to_coverage, *independent);
    let entries = entries.as_chunks::<10>().0;
    for (target, entry) in targets.as_chunks_mut::<8>().0.iter_mut().zip(entries) {
        let [enable, logic, src, dst, op, src_a, dst_a, op_a, _, mask] = *entry;
        if logic != 0 {
            return None;
        }
        *target = [enable, src, dst, op, src_a, dst_a, op_a, mask];
    }
    Some(base)
}

/// Decode a `D3D11_BLEND_DESC`: two flags, then eight 8-field targets.
fn blend_desc(words: &[u32; 66]) -> BlendDesc {
    let [alpha_to_coverage, independent, entries @ ..] = words;
    let mut targets = [TargetBlend::default(); MAX_RENDER_TARGETS];
    for (target, entry) in targets.iter_mut().zip(entries.as_chunks::<8>().0) {
        let [enable, src, dst, op, src_alpha, dst_alpha, op_alpha, mask] = *entry;
        *target = TargetBlend {
            enable: enable != 0,
            src_blend: src,
            dst_blend: dst,
            blend_op: op,
            src_blend_alpha: src_alpha,
            dst_blend_alpha: dst_alpha,
            blend_op_alpha: op_alpha,
            write_mask: u8::try_from(mask & 0xF).unwrap_or(0xF),
        };
    }
    if *independent == 0 {
        targets = [targets[0]; MAX_RENDER_TARGETS];
    }
    BlendDesc {
        alpha_to_coverage: *alpha_to_coverage != 0,
        targets,
    }
}

/// Decode a `D3D11_DEPTH_STENCIL_DESC`, whose two stencil masks are bytes.
fn depth_stencil_desc(words: [u32; 13]) -> DepthStencilDesc {
    let [enable, write, depth_func, stencil, masks, faces @ ..] = words;
    let face = |[fail, depth_fail, pass, compare]: [u32; 4]| StencilFace {
        fail,
        depth_fail,
        pass,
        compare,
    };
    let [f0, f1, f2, f3, b0, b1, b2, b3] = faces;
    let [read_mask, write_mask, ..] = masks.to_le_bytes();
    DepthStencilDesc {
        depth_enable: enable != 0,
        depth_write: write != 0,
        depth_func,
        stencil_enable: stencil != 0,
        stencil_masks: (read_mask, write_mask),
        front: face([f0, f1, f2, f3]),
        back: face([b0, b1, b2, b3]),
    }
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
    let kind = read_u32(&mut *ctx.engine, description)?;
    let Some(object) = alloc_object(ctx, iface)? else {
        return ctx.finish(E_OUTOFMEMORY);
    };
    ctx.state
        .d3d11()
        .insert_query(object, QueryRecord { kind, data: 0 });
    finish_create(ctx, object, out)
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
    let words = match record.kind {
        ResourceKind::Buffer => vec![
            record.width,
            record.usage,
            record.bind,
            record.cpu_access,
            record.misc,
            record.byte_stride,
        ],
        ResourceKind::Texture1D => vec![
            record.width,
            record.mip_levels,
            record.array_size,
            record.format,
            record.usage,
            record.bind,
            record.cpu_access,
            record.misc,
        ],
        ResourceKind::Texture2D => vec![
            record.width,
            record.height,
            record.mip_levels,
            record.array_size,
            record.format,
            record.sample_count,
            0,
            record.usage,
            record.bind,
            record.cpu_access,
            record.misc,
        ],
        ResourceKind::Texture3D => vec![
            record.width,
            record.height,
            record.depth,
            record.mip_levels,
            record.format,
            record.usage,
            record.bind,
            record.cpu_access,
            record.misc,
        ],
    };
    crate::guest_memory::write_bytes(&mut *ctx.engine, out, &description_bytes(&words))
}
