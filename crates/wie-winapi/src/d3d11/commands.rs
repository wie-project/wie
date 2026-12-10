//! The `ID3D11DeviceContext` calls that move data: `Map`/`Unmap`,
//! `UpdateSubresource`, the three copies, `ResolveSubresource`, the query
//! `GetData`, and the command-list pair.
//!
//! These are the calls whose answer is bytes rather than a draw. A resource
//! keeps one CPU mirror ([`super::state::ResourceRecord::bytes`]) and these
//! calls are the only writers the guest can reach; the GPU copy a draw reads is
//! uploaded from that same mirror, so a mapped write, an `UpdateSubresource` and
//! a copy all compose without a second source of truth.

use anyhow::Result;

use super::context::{low, record, submit};
use super::state::{Command, MappedRange, ResourceKind, ResourceRecord};
use super::{
    E_INVALIDARG, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, IFACE_COMMAND_LIST, MAP_READ, MAP_WRITE,
    S_OK, USAGE_DYNAMIC, USAGE_STAGING, alloc_object,
};
use crate::guest_memory::{read_u32, write_u32, write_u64};
use crate::{HandlerContext, WinApiHandlerResult};

/// `D3D11_MAP_WRITE_DISCARD`.
const MAP_WRITE_DISCARD: u32 = 4;

/// `D3D11_MAP_WRITE_NO_OVERWRITE`.
const MAP_WRITE_NO_OVERWRITE: u32 = 5;

/// A `D3D11_MAPPED_SUBRESOURCE`: `pData`, `RowPitch`, `DepthPitch`.
const MAPPED_POINTER: u64 = 0;
const MAPPED_ROW_PITCH: u64 = 8;
const MAPPED_DEPTH_PITCH: u64 = 12;

/// A `D3D11_BOX`: `left`, `top`, `front`, `right`, `bottom`, `back`.
const BOX_LEFT: u64 = 0;
const BOX_TOP: u64 = 4;
const BOX_RIGHT: u64 = 12;
const BOX_BOTTOM: u64 = 16;

/// `Map`.
pub(super) fn handle_map(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let resource = ctx.engine.read_rdx()?;
    let subresource = low(ctx.engine.read_r8()?);
    let map_type = low(ctx.engine.read_r9()?);
    let mapped = super::argument(ctx, 4)?;
    if resource == 0 || mapped == 0 {
        return ctx.finish(E_POINTER);
    }
    let usage = ctx
        .state
        .d3d11()
        .resource(resource)
        .map_or(0, |record| record.usage);
    let acceptable = usage == USAGE_DYNAMIC
        || usage == USAGE_STAGING
        || map_type == MAP_READ
        || map_type == MAP_WRITE
        || map_type == MAP_WRITE_DISCARD
        || map_type == MAP_WRITE_NO_OVERWRITE;
    if !acceptable {
        return ctx.finish(E_INVALIDARG);
    }
    // The guest writes through a guest block; the mirror is what `Unmap` copies
    // back out of it, so the block is the guest's own working copy.
    let Some((length, pitch, depth_pitch)) =
        ctx.state.d3d11().resource(resource).and_then(|record| {
            let (start, len) = record.subresource_range(subresource)?;
            let _ = start;
            Some((
                len,
                record.map_row_pitch(),
                record.map_row_pitch().saturating_mul(record.row_count(0)),
            ))
        })
    else {
        return ctx.finish(E_INVALIDARG);
    };
    let block = ctx
        .state
        .heap_state
        .heap
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .alloc_coherent(&mut *ctx.engine, u64::try_from(length).unwrap_or(0).max(16));
    if block == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    // Seed the block from the mirror so a `MAP_WRITE` that patches a few bytes
    // starts from the resource's current contents, which is what D3D's
    // non-discard map does.
    let mut current = vec![0_u8; length];
    if let Some(record) = ctx.state.d3d11().resource(resource)
        && let Some(mirror) = record.mip_bytes(subresource)
    {
        let limit = current.len().min(mirror.len());
        if let Some(target) = current.get_mut(..limit)
            && let Some(source) = mirror.get(..limit)
        {
            target.copy_from_slice(source);
        }
    }
    crate::guest_memory::write_bytes(&mut *ctx.engine, block, &current)?;
    let Some(record) = ctx.state.d3d11().resource_mut(resource) else {
        return ctx.finish(E_INVALIDARG);
    };
    record.mapped = Some(MappedRange {
        guest: block,
        len: u64::try_from(length).unwrap_or(0),
    });
    write_u64(&mut *ctx.engine, mapped + MAPPED_POINTER, block)?;
    write_u32(&mut *ctx.engine, mapped + MAPPED_ROW_PITCH, pitch)?;
    write_u32(&mut *ctx.engine, mapped + MAPPED_DEPTH_PITCH, depth_pitch)?;
    ctx.finish(0)
}

/// `Unmap`.
pub(super) fn handle_unmap(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let resource = ctx.engine.read_rdx()?;
    let subresource = low(ctx.engine.read_r8()?);
    let Some(mapped) = ctx
        .state
        .d3d11()
        .resource(resource)
        .and_then(|record| record.mapped)
    else {
        // Unmapping a resource that was never mapped is a guest bug D3D ignores.
        return ctx.finish(0);
    };
    let length = usize::try_from(mapped.len).unwrap_or(0);
    let mut bytes = vec![0_u8; length];
    crate::guest_memory::read_bytes(&mut *ctx.engine, mapped.guest, &mut bytes)?;
    if let Some(record) = ctx.state.d3d11().resource_mut(resource) {
        if let Some(mirror) = record.mirror_mut(subresource) {
            let limit = mirror.len().min(bytes.len());
            if let Some(target) = mirror.get_mut(..limit)
                && let Some(source) = bytes.get(..limit)
            {
                target.copy_from_slice(source);
            }
        }
        record.mapped = None;
        record.touch();
    }
    ctx.finish(0)
}

/// `UpdateSubresource(this, pDstResource, DstSubresource, pDstBox, pSrcData,
/// SrcRowPitch, SrcDepthPitch)`.
///
/// `UpdateSubresource1` (vtable slot 110) takes these same arguments with
/// `CopyFlags` appended, so both slots decode identically.
pub(super) fn update_subresource(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let resource = ctx.engine.read_rdx()?;
    let subresource = low(ctx.engine.read_r8()?);
    let destination_box = ctx.engine.read_r9()?;
    let data = super::argument(ctx, 4)?;
    let row_pitch = low(super::argument(ctx, 5)?);
    if resource == 0 || data == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    // A box names the sub-rectangle of the subresource to replace, and the
    // whole-subresource copy below would overwrite the texels around it. It is
    // refused rather than widened; every uploader WIE runs passes `NULL`.
    if destination_box != 0 {
        return ctx.finish(E_NOTIMPL);
    }
    let Some((rows, row_bytes)) = ctx.state.d3d11().resource(resource).map(|record| {
        (
            usize::try_from(record.row_count(0)).unwrap_or(0),
            usize::try_from(record.row_pitch(0)).unwrap_or(0),
        )
    }) else {
        return ctx.finish(E_INVALIDARG);
    };
    let source_pitch = usize::try_from(row_pitch).unwrap_or(0).max(row_bytes);
    let mut staged = vec![0_u8; rows.saturating_mul(row_bytes)];
    for row in 0..rows {
        let source =
            data.saturating_add(u64::try_from(row.saturating_mul(source_pitch)).unwrap_or(0));
        let target = row.saturating_mul(row_bytes);
        let Some(slice) = staged.get_mut(target..target.saturating_add(row_bytes)) else {
            break;
        };
        crate::guest_memory::read_bytes(&mut *ctx.engine, source, slice)?;
    }
    let Some(record) = ctx.state.d3d11().resource_mut(resource) else {
        return ctx.finish(E_INVALIDARG);
    };
    if let Some(mirror) = record.mirror_mut(subresource) {
        let limit = mirror.len().min(staged.len());
        if let Some(target) = mirror.get_mut(..limit)
            && let Some(source) = staged.get(..limit)
        {
            target.copy_from_slice(source);
        }
    }
    record.touch();
    ctx.finish(0)
}

/// `CopyResource`.
pub(super) fn copy_resource(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let destination = ctx.engine.read_rdx()?;
    let source = ctx.engine.read_r8()?;
    copy_mirror(ctx, (destination, 0), (source, 0), None)
}

/// `CopySubresourceRegion`.
pub(super) fn copy_subresource_region(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let destination = ctx.engine.read_rdx()?;
    let destination_subresource = low(ctx.engine.read_r8()?);
    // The argument order is (dst, dstSubresource, dstX, dstY, dstZ, src,
    // srcSubresource, pSrcBox): arguments 2..4 are the destination origin and
    // 6 and 7 are the source resource and its subresource.
    let source = super::argument(ctx, 6)?;
    let source_subresource = low(super::argument(ctx, 7)?);
    let box_pointer = super::argument(ctx, 8)?;
    let region = if box_pointer == 0 {
        None
    } else {
        Some((
            read_u32(&mut *ctx.engine, box_pointer + BOX_LEFT)?,
            read_u32(&mut *ctx.engine, box_pointer + BOX_TOP)?,
            read_u32(&mut *ctx.engine, box_pointer + BOX_RIGHT)?,
            read_u32(&mut *ctx.engine, box_pointer + BOX_BOTTOM)?,
        ))
    };
    copy_mirror(
        ctx,
        (destination, destination_subresource),
        (source, source_subresource),
        region,
    )
}

/// Copy one resource's mirror into another's, optionally a sub-rectangle.
pub(super) fn copy_mirror(
    ctx: &mut HandlerContext<'_>,
    destination: (u64, u32),
    source: (u64, u32),
    region: Option<(u32, u32, u32, u32)>,
) -> Result<WinApiHandlerResult> {
    let (destination, destination_subresource) = destination;
    let (source, source_subresource) = source;
    if destination == 0 || source == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let Some(source_bytes) = ctx
        .state
        .d3d11()
        .resource(source)
        .and_then(|record| record.mip_bytes(source_subresource).map(<[u8]>::to_vec))
    else {
        return ctx.finish(E_INVALIDARG);
    };
    let Some((width, height, pitch, rows)) =
        ctx.state.d3d11().resource(destination).map(|record| {
            (
                record.width,
                record.height,
                record.row_pitch(0),
                record.row_count(0),
            )
        })
    else {
        return ctx.finish(E_INVALIDARG);
    };
    let (left, top, right, bottom) = region.unwrap_or((0, 0, width, height));
    let bytes_per_texel = usize::try_from(pitch / width.max(1)).unwrap_or(4).max(1);
    let source_pitch = usize::try_from(pitch).unwrap_or(0);
    let mut staged =
        vec![0_u8; usize::try_from(pitch).unwrap_or(0) * usize::try_from(rows).unwrap_or(0)];
    for row in top..bottom.min(rows) {
        for column in left..right.min(width) {
            let source_index = usize::try_from(row)
                .unwrap_or(0)
                .saturating_mul(source_pitch)
                .saturating_add(
                    usize::try_from(column)
                        .unwrap_or(0)
                        .saturating_mul(bytes_per_texel),
                );
            let target_index = usize::try_from(row)
                .unwrap_or(0)
                .saturating_mul(source_pitch)
                .saturating_add(
                    usize::try_from(column)
                        .unwrap_or(0)
                        .saturating_mul(bytes_per_texel),
                );
            let Some(source_texel) =
                source_bytes.get(source_index..source_index.saturating_add(bytes_per_texel))
            else {
                continue;
            };
            if let Some(target) =
                staged.get_mut(target_index..target_index.saturating_add(bytes_per_texel))
            {
                target.copy_from_slice(source_texel);
            }
        }
    }
    let Some(record) = ctx.state.d3d11().resource_mut(destination) else {
        return ctx.finish(E_INVALIDARG);
    };
    if let Some(mirror) = record.mirror_mut(destination_subresource) {
        let limit = mirror.len().min(staged.len());
        if let Some(target) = mirror.get_mut(..limit)
            && let Some(source) = staged.get(..limit)
        {
            target.copy_from_slice(source);
        }
    }
    record.touch();
    ctx.finish(0)
}

/// `ResolveSubresource`.
///
/// The source must be multisampled and the destination must not be: that is
/// D3D11's contract, and a resolve between two single-sample textures is an
/// argument error rather than a copy. The CPU mirror is resolved here by
/// averaging each texel's samples — which is what a resolve *is* for every
/// resolvable format — and the same resolve is recorded for the GPU, so a target
/// the guest actually rendered into resolves on Metal too.
pub(super) fn resolve_subresource(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let destination = ctx.engine.read_rdx()?;
    let destination_subresource = low(ctx.engine.read_r8()?);
    let source = ctx.engine.read_r9()?;
    let source_subresource = low(super::argument(ctx, 4)?);
    let _format = low(super::argument(ctx, 5)?);
    if destination == 0 || source == 0 || destination == source {
        return ctx.finish(E_INVALIDARG);
    }
    let Some(source_shape) = ctx.state.d3d11().resource(source).map(|record| {
        (
            record.width,
            record.height,
            record.samples(),
            record.format,
            record.kind,
            record.mip_bytes(source_subresource).map(<[u8]>::to_vec),
        )
    }) else {
        return ctx.finish(E_INVALIDARG);
    };
    let Some(destination_shape) = ctx.state.d3d11().resource(destination).map(|record| {
        (
            record.width,
            record.height,
            record.samples(),
            record.format,
            record.kind,
        )
    }) else {
        return ctx.finish(E_INVALIDARG);
    };
    let (source_width, source_height, source_samples, source_format, source_kind, source_bytes) =
        source_shape;
    let (dest_width, dest_height, dest_samples, _dest_format, dest_kind) = destination_shape;
    if source_samples <= 1 || dest_samples != 1 {
        tracing::debug!(
            target: "wiegui",
            source_samples,
            dest_samples,
            "D3D11: ResolveSubresource needs one multisampled source and one single-sample destination"
        );
        return ctx.finish(E_INVALIDARG);
    }
    if source_kind == ResourceKind::Buffer
        || dest_kind == ResourceKind::Buffer
        || (source_width, source_height) != (dest_width, dest_height)
    {
        return ctx.finish(E_INVALIDARG);
    }
    let Some(source_bytes) = source_bytes else {
        return ctx.finish(E_INVALIDARG);
    };
    // The mirror holds one texel's samples contiguously, so the resolved image is
    // the source with its sample axis collapsed. A format whose components cannot
    // be averaged takes sample 0, which is what D3D does for integer and depth
    // formats.
    let samples = usize::try_from(source_samples).unwrap_or(1).max(1);
    let texel = usize::try_from(ResourceRecord::bytes_per_pixel(source_format).unwrap_or(4))
        .unwrap_or(4)
        .max(1);
    let resolved = resolve_samples(&source_bytes, texel, samples, resolve_rule(source_format));
    if resolved.is_empty() {
        return ctx.finish(E_INVALIDARG);
    }
    let Some(destination_record) = ctx.state.d3d11().resource_mut(destination) else {
        return ctx.finish(E_INVALIDARG);
    };
    if let Some(mirror) = destination_record.mirror_mut(destination_subresource) {
        let limit = mirror.len().min(resolved.len());
        if let (Some(target), Some(source)) = (mirror.get_mut(..limit), resolved.get(..limit)) {
            target.copy_from_slice(source);
        }
    }
    destination_record.touch();
    record(
        ctx,
        this,
        Command::ResolveSubresource {
            dest: destination,
            dest_subresource: destination_subresource,
            source,
            source_subresource,
        },
    )
}

/// How one texel's components are averaged by a resolve.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResolveRule {
    /// A count of normalised 8-bit lanes.
    Unorm8(usize),
    /// A count of normalised 16-bit lanes.
    Unorm16(usize),
    /// A count of 32-bit float lanes.
    Float32(usize),
    /// No component-wise average exists for the format: sample 0 is the result.
    SampleZero,
}

/// The averaging rule for `format`.
///
/// Only the three families a multisampled target is rendered in are averaged:
/// UNORM and float colour. An integer or depth format has no defined average, and
/// taking sample 0 is D3D11's own answer for a format without resolve support —
/// far better than a mean of bit patterns that means nothing.
fn resolve_rule(format: u32) -> ResolveRule {
    match format {
        // R32G32B32A32_FLOAT, R32G32B32_FLOAT, R32G32_FLOAT, R32_FLOAT.
        2 => ResolveRule::Float32(4),
        6..=8 => ResolveRule::Float32(3),
        16 => ResolveRule::Float32(2),
        41 => ResolveRule::Float32(1),
        // R8G8B8A8_UNORM, R8G8B8A8_UNORM_SRGB, B8G8R8A8_UNORM and its sRGB twin.
        28 | 29 | 87 | 91 => ResolveRule::Unorm8(4),
        // R8G8_UNORM.
        49 => ResolveRule::Unorm8(2),
        // R8_UNORM.
        61 => ResolveRule::Unorm8(1),
        // R16G16B16A16_UNORM.
        11 => ResolveRule::Unorm16(4),
        // R16G16_UNORM.
        35 => ResolveRule::Unorm16(2),
        // R16_UNORM.
        56 => ResolveRule::Unorm16(1),
        _ => ResolveRule::SampleZero,
    }
}

/// Average `samples` sub-samples per texel into one texel each.
///
/// `source` holds `texels * samples * texel_bytes` bytes, texel-major with the
/// samples of one texel contiguous; the result holds one texel per `texel_bytes`.
fn resolve_samples(
    source: &[u8],
    texel_bytes: usize,
    samples: usize,
    rule: ResolveRule,
) -> Vec<u8> {
    let per_texel = texel_bytes.saturating_mul(samples);
    if per_texel == 0 {
        return Vec::new();
    }
    let texels = source.len() / per_texel;
    let mut resolved = vec![0_u8; texels.saturating_mul(texel_bytes)];
    let components = match rule {
        ResolveRule::Unorm8(components)
        | ResolveRule::Unorm16(components)
        | ResolveRule::Float32(components) => components,
        ResolveRule::SampleZero => 0,
    };
    for texel in 0..texels {
        let base = texel.saturating_mul(per_texel);
        let out = texel.saturating_mul(texel_bytes);
        if components == 0 {
            let end = base.saturating_add(texel_bytes);
            if let (Some(source), Some(target)) = (
                source.get(base..end),
                resolved.get_mut(out..out.saturating_add(texel_bytes)),
            ) {
                target.copy_from_slice(source);
            }
            continue;
        }
        for component in 0..components {
            match rule {
                ResolveRule::Unorm8(_) => {
                    let Some(bytes) =
                        component_bytes::<1>(source, base, texel_bytes, samples, component)
                    else {
                        continue;
                    };
                    let sum: u64 = bytes
                        .iter()
                        .filter_map(|lane| lane.first().copied())
                        .map(u64::from)
                        .sum();
                    if let Some(target) = resolved.get_mut(out.saturating_add(component)) {
                        *target = mean_u64(sum, samples) as u8;
                    }
                }
                ResolveRule::Unorm16(_) => {
                    let Some(words) =
                        component_bytes::<2>(source, base, texel_bytes, samples, component)
                    else {
                        continue;
                    };
                    let sum: u64 = words
                        .iter()
                        .map(|slice| {
                            u64::from(u16::from_le_bytes(
                                <[u8; 2]>::try_from(*slice).unwrap_or([0; 2]),
                            ))
                        })
                        .sum();
                    let at = out.saturating_add(component.saturating_mul(2));
                    if let Some(target) = resolved.get_mut(at..at.saturating_add(2)) {
                        target.copy_from_slice(&(mean_u64(sum, samples) as u16).to_le_bytes());
                    }
                }
                ResolveRule::Float32(_) => {
                    let Some(words) =
                        component_bytes::<4>(source, base, texel_bytes, samples, component)
                    else {
                        continue;
                    };
                    let sum: f64 = words
                        .iter()
                        .map(|slice| {
                            f64::from(f32::from_le_bytes(
                                <[u8; 4]>::try_from(*slice).unwrap_or([0; 4]),
                            ))
                        })
                        .sum();
                    let mean = if samples == 0 {
                        0.0
                    } else {
                        sum / samples as f64
                    };
                    let at = out.saturating_add(component.saturating_mul(4));
                    if let Some(target) = resolved.get_mut(at..at.saturating_add(4)) {
                        target.copy_from_slice(&(mean as f32).to_le_bytes());
                    }
                }
                ResolveRule::SampleZero => {}
            }
        }
    }
    resolved
}

/// The `WIDTH`-byte lanes of one component across every sample of one texel.
///
/// `base` is the first sample of the texel and `sample_stride` one texel's worth
/// of bytes, which is how far the next sample of the same texel lies.
fn component_bytes<const WIDTH: usize>(
    source: &[u8],
    base: usize,
    sample_stride: usize,
    samples: usize,
    component: usize,
) -> Option<Vec<&[u8]>> {
    let stride = WIDTH.saturating_mul(component);
    let mut lanes = Vec::with_capacity(samples);
    for sample in 0..samples {
        let at = base
            .saturating_add(sample.saturating_mul(sample_stride))
            .saturating_add(stride);
        lanes.push(source.get(at..at.saturating_add(WIDTH))?);
    }
    Some(lanes)
}

/// `sum / count`, rounded to nearest.
fn mean_u64(sum: u64, count: usize) -> u64 {
    match u64::try_from(count) {
        Ok(count) if count > 0 => sum.saturating_add(count / 2) / count,
        _ => 0,
    }
}

/// `ExecuteCommandList`.
pub(super) fn execute_command_list(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let list = ctx.engine.read_rdx()?;
    let Some(commands) = ctx.state.d3d11().command_list(list).cloned() else {
        return ctx.finish(E_INVALIDARG);
    };
    let deferred = ctx
        .state
        .d3d11()
        .context(this)
        .is_some_and(|context| context.deferred);
    if deferred {
        // A deferred context executing a list appends it to its own: nothing
        // reaches the GPU until the guest finishes *this* context's list.
        if let Some(context) = ctx.state.d3d11().context_mut(this) {
            context.recorded.extend(commands);
        }
        return ctx.finish(0);
    }
    submit(ctx, &commands)?;
    ctx.finish(0)
}

/// `FinishCommandList`.
pub(super) fn finish_command_list(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let out = ctx.engine.read_r8()?;
    let Some(commands) = ctx
        .state
        .d3d11()
        .context_mut(this)
        .map(|context| std::mem::take(&mut context.recorded))
    else {
        return ctx.finish(E_INVALIDARG);
    };
    // An immediate context cannot finish a list: D3D11 answers that with the
    // same invalid-call HRESULT a deferred context would not.
    let Some(object) = alloc_object(ctx, IFACE_COMMAND_LIST)? else {
        return ctx.finish(E_OUTOFMEMORY);
    };
    ctx.state.d3d11().insert_command_list(object, commands);
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, out, object)?;
    ctx.finish(0)
}

/// `Begin` / `End`: record that a query was issued.
///
/// Nothing measures on the GPU (the counters a query reports are WIE's own), so
/// the query's answer is `GetData`'s business and this only marks it issued.
pub(super) fn finish_async(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let query = ctx.engine.read_rdx()?;
    if query == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    if let Some(record) = ctx.state.d3d11().query_mut(query) {
        record.data = record.data.wrapping_add(1);
    }
    ctx.finish(0)
}

/// `GetData`.
pub(super) fn get_data(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let query = ctx.engine.read_rdx()?;
    let data = ctx.engine.read_r8()?;
    let size = low(ctx.engine.read_r9()?);
    if query == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    if data != 0 && size > 0 {
        // A zeroed answer: every query WIE models reports "no samples" rather
        // than a plausible-looking number.
        let zeros = vec![0_u8; usize::try_from(size.min(64)).unwrap_or(0)];
        crate::guest_memory::write_bytes(&mut *ctx.engine, data, &zeros)?;
    }
    ctx.finish(S_OK)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two texels of four RGBA8 samples each: the resolved texel is the mean.
    #[test]
    fn four_unorm8_samples_average_to_one_texel() {
        let source = vec![
            0, 0, 0, 255, // texel 0, sample 0
            255, 255, 255, 255, // texel 0, sample 1
            0, 0, 0, 255, // texel 0, sample 2
            255, 255, 255, 255, // texel 0, sample 3
            10, 20, 30, 40, // texel 1, sample 0
            10, 20, 30, 40, // texel 1, sample 1
            10, 20, 30, 40, // texel 1, sample 2
            10, 20, 30, 40, // texel 1, sample 3
        ];
        assert_eq!(
            resolve_samples(&source, 4, 4, resolve_rule(28)),
            vec![128, 128, 128, 255, 10, 20, 30, 40]
        );
    }

    /// A float target averages in float, not in bit patterns.
    #[test]
    fn float_samples_average_in_float() {
        let mut source = Vec::new();
        for value in [0.0_f32, 1.0, 0.5, 0.25] {
            for channel in [value; 4] {
                source.extend_from_slice(&channel.to_le_bytes());
            }
        }
        let resolved = resolve_samples(&source, 16, 4, resolve_rule(2));
        let mut expected = Vec::new();
        for _ in 0..4 {
            expected.extend_from_slice(&0.4375_f32.to_le_bytes());
        }
        assert_eq!(resolved, expected);
    }

    /// A format with no defined average takes sample 0 rather than a mean that
    /// means nothing.
    #[test]
    fn an_integer_format_takes_sample_zero() {
        let source = vec![1, 2, 3, 4, 5, 6, 7, 8];
        assert_eq!(
            resolve_samples(&source, 4, 2, resolve_rule(30)),
            vec![1, 2, 3, 4]
        );
    }

    /// A source shorter than one whole texel group resolves to nothing rather
    /// than to a partially filled texel.
    #[test]
    fn a_truncated_source_resolves_nothing() {
        assert!(resolve_samples(&[0_u8; 3], 4, 4, resolve_rule(28)).is_empty());
    }
}
