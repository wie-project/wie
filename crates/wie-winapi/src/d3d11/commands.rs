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

use super::context::{low, submit};
use super::state::MappedRange;
use super::{
    E_INVALIDARG, E_OUTOFMEMORY, E_POINTER, IFACE_COMMAND_LIST, MAP_READ, MAP_WRITE, S_OK,
    USAGE_DYNAMIC, USAGE_STAGING, alloc_object,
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

/// `UpdateSubresource`.
pub(super) fn update_subresource(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let resource = ctx.engine.read_rdx()?;
    let subresource = low(ctx.engine.read_r8()?);
    let data = ctx.engine.read_r9()?;
    let row_pitch = low(super::argument(ctx, 4)?);
    if resource == 0 || data == 0 {
        return ctx.finish(E_INVALIDARG);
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
/// WIE's textures are single-sample, so the resolve is a copy of the source
/// into the destination.
pub(super) fn resolve_subresource(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let destination = ctx.engine.read_rdx()?;
    let destination_subresource = low(ctx.engine.read_r8()?);
    let source = ctx.engine.read_r9()?;
    let source_subresource = low(super::argument(ctx, 4)?);
    let _format = low(super::argument(ctx, 5)?);
    copy_mirror(
        ctx,
        (destination, destination_subresource),
        (source, source_subresource),
        None,
    )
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
