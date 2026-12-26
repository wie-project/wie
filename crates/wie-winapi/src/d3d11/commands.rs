//! The `ID3D11DeviceContext` calls that move data: `Map`/`Unmap`,
//! `UpdateSubresource`, the three copies, `ResolveSubresource`, the query
//! `GetData`, and the command-list pair.
//!
//! These are the calls whose answer is bytes rather than a draw. Until a
//! texture is used on the GPU its texels live in the CPU mirror
//! ([`super::state::ResourceRecord::bytes`]) and a write here is a plain copy;
//! from then on a write is a [`Command`] ordered with the draws around it, and a
//! read brings the mirror back up to date first. Buffers stay in the mirror: a
//! write gives the next draw a fresh Metal buffer.

use anyhow::Result;
use safe_metal::blit::TextureRegion;

use super::context::{low, record, submit, sync_mirror};
use super::resources::read_texels;
use super::state::{Command, MappedRange, ResourceKind, ResourceRecord};
use super::{
    E_INVALIDARG, E_OUTOFMEMORY, E_POINTER, IFACE_COMMAND_LIST, MAP_READ, S_OK, alloc_object,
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

/// `D3D11_QUERY` values [`get_data`] answers with more than zeros.
const QUERY_EVENT: u32 = 0;
const QUERY_OCCLUSION: u32 = 1;
const QUERY_TIMESTAMP: u32 = 2;
const QUERY_TIMESTAMP_DISJOINT: u32 = 3;
const QUERY_OCCLUSION_PREDICATE: u32 = 5;

/// Read an optional `D3D11_BOX`: `left, top, front, right, bottom, back`.
fn read_box(ctx: &mut HandlerContext<'_>, address: u64) -> Result<Option<[u32; 6]>> {
    if address == 0 {
        return Ok(None);
    }
    let mut bounds = [0_u32; 6];
    for (field, offset) in bounds.iter_mut().zip((0_u64..).step_by(4)) {
        *field = read_u32(&mut *ctx.engine, address.saturating_add(offset))?;
    }
    Ok(Some(bounds))
}

/// `Map(this, pResource, Subresource, MapType, MapFlags, pMappedResource)`.
pub(super) fn handle_map(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let resource = ctx.engine.read_rdx()?;
    let subresource = low(ctx.engine.read_r8()?);
    let map_type = low(ctx.engine.read_r9()?);
    // Argument 4 is `MapFlags`: `DO_NOT_WAIT` is ignored, the readback a map may
    // need is waited for.
    let mapped = super::argument(ctx, 5)?;
    if resource == 0 || mapped == 0 {
        return ctx.finish(E_POINTER);
    }
    if !(MAP_READ..=MAP_WRITE_NO_OVERWRITE).contains(&map_type) {
        return ctx.finish(E_INVALIDARG);
    }
    let discard = map_type == MAP_WRITE_DISCARD;
    let keeps = map_type >= MAP_WRITE_DISCARD
        && ctx
            .state
            .d3d11()
            .resource(resource)
            .is_some_and(ResourceRecord::keeps_block);
    let kept = ctx
        .state
        .d3d11()
        .resource(resource)
        .filter(|record| keeps && record.block.guest != 0 && (discard || record.block.newer))
        .map(|record| record.block.guest);
    if !discard && kept.is_none() {
        sync_mirror(ctx, resource);
    }
    let Some((region, row, plane, seed)) =
        ctx.state.d3d11().resource(resource).and_then(|record| {
            let region = record.region(subresource, None)?;
            let (row, plane) = record.region_pitches(&region);
            // Everything but a discard starts from the current contents.
            let seed = if discard || kept.is_some() {
                None
            } else {
                record.read_region(&region)
            };
            Some((record.region_len(&region), row, plane, seed))
        })
    else {
        return ctx.finish(E_INVALIDARG);
    };
    let block = match kept {
        Some(block) => block,
        None => ctx
            .state
            .heap_state
            .heap
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .alloc_coherent(&mut *ctx.engine, u64::try_from(region).unwrap_or(0).max(16)),
    };
    if block == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    if let Some(seed) = seed {
        crate::guest_memory::write_bytes(&mut *ctx.engine, block, &seed)?;
    }
    if let Some(record) = ctx.state.d3d11().resource_mut(resource) {
        record.mapped.push(MappedRange {
            subresource,
            guest: block,
            len: region,
            write: map_type != MAP_READ,
            kept: keeps.then_some(discard),
        });
        let previous = keeps.then(|| std::mem::replace(&mut record.block.guest, block));
        if let Some(previous) = previous.filter(|previous| *previous != 0 && *previous != block) {
            super::free_block(ctx, previous);
        }
    }
    write_u64(&mut *ctx.engine, mapped + MAPPED_POINTER, block)?;
    write_u32(&mut *ctx.engine, mapped + MAPPED_ROW_PITCH, row)?;
    write_u32(&mut *ctx.engine, mapped + MAPPED_DEPTH_PITCH, plane)?;
    ctx.finish(S_OK)
}

/// `Unmap`.
pub(super) fn handle_unmap(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let resource = ctx.engine.read_rdx()?;
    let subresource = low(ctx.engine.read_r8()?);
    let Some((mapped, region)) = ctx.state.d3d11().resource_mut(resource).and_then(|record| {
        let index = record
            .mapped
            .iter()
            .position(|range| range.subresource == subresource)?;
        let mapped = record.mapped.swap_remove(index);
        if let Some(discard) = mapped.kept {
            record.block_written(discard);
        }
        Some((mapped, record.region(subresource, None)?))
    }) else {
        // Unmapping a resource that was never mapped is a guest bug D3D ignores.
        return ctx.finish(S_OK);
    };
    if mapped.kept.is_some() {
        return ctx.finish(S_OK);
    }
    let mut texels = vec![0_u8; if mapped.write { mapped.len } else { 0 }];
    let read = crate::guest_memory::read_bytes(&mut *ctx.engine, mapped.guest, &mut texels);
    super::free_block(ctx, mapped.guest);
    read?;
    if mapped.write {
        write_texels(ctx, this, resource, region, texels)?;
    }
    ctx.finish(S_OK)
}

/// Write tightly packed `texels` over `region` of `resource`: into the mirror
/// while that is what the GPU copy will be made from, else as an ordered upload.
pub(super) fn write_texels(
    ctx: &mut HandlerContext<'_>,
    context: u64,
    resource: u64,
    region: TextureRegion,
    texels: Vec<u8>,
) -> Result<()> {
    let state = ctx.state.d3d11();
    let deferred = state.context(context).is_some_and(|record| record.deferred);
    let resident = state.is_resident(resource);
    let Some(target) = state.resource(resource) else {
        return Ok(());
    };
    let is_buffer = target.kind == ResourceKind::Buffer;
    if !is_buffer && (deferred || resident || target.swap_chain.is_some()) {
        let pitches = target.region_pitches(&region);
        let command = Command::Upload {
            dest: resource,
            region,
            bytes: texels,
            pitches,
        };
        return record(ctx, context, command);
    }
    if is_buffer {
        // A partial write keeps what the GPU wrote around it.
        sync_mirror(ctx, resource);
    }
    if let Some(target) = ctx.state.d3d11().resource_mut(resource) {
        target.write_region(&region, &texels);
    }
    Ok(())
}

/// `UpdateSubresource(this, pDstResource, DstSubresource, pDstBox, pSrcData,
/// SrcRowPitch, SrcDepthPitch)`.
///
/// `UpdateSubresource1` takes these same arguments with `CopyFlags` appended, so
/// both slots decode identically. `pSrcData` is the box's own first texel.
pub(super) fn update_subresource(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let resource = ctx.engine.read_rdx()?;
    let subresource = low(ctx.engine.read_r8()?);
    let bounds = ctx.engine.read_r9()?;
    let data = super::argument(ctx, 4)?;
    let pitches = (low(super::argument(ctx, 5)?), low(super::argument(ctx, 6)?));
    if resource == 0 || data == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let bounds = read_box(ctx, bounds)?;
    let Some(shape) = ctx.state.d3d11().resource(resource).map(shape_of) else {
        return ctx.finish(E_INVALIDARG);
    };
    if shape.subresource(subresource).is_none() {
        return ctx.finish(E_INVALIDARG);
    }
    let Some(region) = shape.region(subresource, bounds) else {
        // An empty box updates nothing.
        return ctx.finish(S_OK);
    };
    let texels = read_texels(ctx, &shape, &region, data, pitches)?;
    write_texels(ctx, this, resource, region, texels)?;
    ctx.finish(S_OK)
}

/// `record`'s description without its contents, for sizing a copy while the
/// state table is not borrowed.
pub(super) fn shape_of(record: &ResourceRecord) -> ResourceRecord {
    ResourceRecord {
        format: record.format,
        width: record.width,
        height: record.height,
        depth: record.depth,
        mip_levels: record.mip_levels,
        array_size: record.array_size,
        sample_count: record.sample_count,
        ..ResourceRecord::new(record.kind)
    }
}

/// `CopyResource`: every subresource, whole.
pub(super) fn copy_resource(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let destination = ctx.engine.read_rdx()?;
    let source = ctx.engine.read_r8()?;
    let state = ctx.state.d3d11();
    let (Some(shape), true) = (
        state.resource(source).map(shape_of),
        state.resource(destination).is_some() && source != destination,
    ) else {
        return ctx.finish(E_INVALIDARG);
    };
    for sub in 0..shape.mip_levels.saturating_mul(shape.array_size) {
        if let Some(region) = shape.region(sub, None) {
            copy_region(ctx, this, (destination, sub, [0; 3]), source, region)?;
        }
    }
    ctx.finish(S_OK)
}

/// `CopySubresourceRegion(this, pDstResource, DstSubresource, DstX, DstY, DstZ,
/// pSrcResource, SrcSubresource, pSrcBox)`.
pub(super) fn copy_subresource_region(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let destination = ctx.engine.read_rdx()?;
    let destination_subresource = low(ctx.engine.read_r8()?);
    let origin = [
        low(ctx.engine.read_r9()?),
        low(super::argument(ctx, 4)?),
        low(super::argument(ctx, 5)?),
    ];
    let source = super::argument(ctx, 6)?;
    let source_subresource = low(super::argument(ctx, 7)?);
    let bounds = super::argument(ctx, 8)?;
    let bounds = read_box(ctx, bounds)?;
    let state = ctx.state.d3d11();
    let (Some(shape), true) = (
        state.resource(source).map(shape_of),
        state.resource(destination).is_some(),
    ) else {
        return ctx.finish(E_INVALIDARG);
    };
    if shape.subresource(source_subresource).is_none() {
        return ctx.finish(E_INVALIDARG);
    }
    if let Some(region) = shape.region(source_subresource, bounds) {
        copy_region(
            ctx,
            this,
            (destination, destination_subresource, origin),
            source,
            region,
        )?;
    }
    ctx.finish(S_OK)
}

/// Copy `region` of `source` to `(resource, subresource, origin)`.
///
/// A source whose mirror is current is copied as bytes, like any other CPU
/// write; one the GPU drew into, or a swap chain buffer, is copied on the GPU.
fn copy_region(
    ctx: &mut HandlerContext<'_>,
    context: u64,
    (destination, subresource, origin): (u64, u32, [u32; 3]),
    source: u64,
    mut region: TextureRegion,
) -> Result<()> {
    let state = ctx.state.d3d11();
    let deferred = state.context(context).is_some_and(|record| record.deferred);
    let (Some(from), Some(to)) = (state.resource(source), state.resource(destination)) else {
        return Ok(());
    };
    let Some((mip, slice)) = to.subresource(subresource) else {
        return Ok(());
    };
    if (from.kind == ResourceKind::Buffer) != (to.kind == ResourceKind::Buffer) {
        return Ok(());
    }
    // D3D11 drops a copy that leaves the destination; Metal would refuse it, so
    // what does fit is copied. A compressed level's last block may reach past
    // the texels it has.
    let extent = to.mip_extent(mip);
    for axis in 0..3 {
        let room = extent[axis].saturating_sub(origin[axis]);
        region.size[axis] = region.size[axis].min(room);
    }
    if region.size.contains(&0) {
        return Ok(());
    }
    let is_buffer = from.kind == ResourceKind::Buffer;
    let on_gpu = from.gpu_newer
        || from.swap_chain.is_some()
        || deferred
        || from.samples() > 1
        || from.region_len(&region) != to.region_len(&region);
    if !is_buffer && on_gpu {
        let command = Command::CopyTexture {
            dest: destination,
            target: (slice, mip, origin),
            source,
            region,
        };
        return record(ctx, context, command);
    }
    sync_mirror(ctx, source);
    let texels = ctx
        .state
        .d3d11()
        .resource(source)
        .and_then(|from| from.read_region(&region));
    let Some(texels) = texels else {
        return Ok(());
    };
    let target = TextureRegion {
        slice,
        mip,
        origin,
        size: region.size,
    };
    write_texels(ctx, context, destination, target, texels)
}

/// `ResolveSubresource`.
///
/// The source must be multisampled and the destination must not be: that is
/// D3D11's contract, and a resolve between two single-sample textures is an
/// argument error rather than a copy. A source the GPU rendered is resolved by
/// Metal. One the guest only wrote from the CPU has no GPU samples (Metal cannot
/// upload them), so its mirror is averaged here instead — which is what a
/// resolve *is* for every resolvable format.
pub(super) fn resolve_subresource(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let destination = ctx.engine.read_rdx()?;
    let destination_subresource = low(ctx.engine.read_r8()?);
    let source = ctx.engine.read_r9()?;
    let source_subresource = low(super::argument(ctx, 4)?);
    let format = low(super::argument(ctx, 5)?);
    if destination == 0 || source == 0 || destination == source {
        return ctx.finish(E_INVALIDARG);
    }
    let state = ctx.state.d3d11();
    let deferred = state.context(this).is_some_and(|record| record.deferred);
    let (Some(from), Some(to)) = (state.resource(source), state.resource(destination)) else {
        return ctx.finish(E_INVALIDARG);
    };
    if from.samples() <= 1
        || to.samples() != 1
        || from.kind == ResourceKind::Buffer
        || to.kind == ResourceKind::Buffer
    {
        tracing::debug!(
            target: "wiegui",
            source_samples = from.samples(),
            dest_samples = to.samples(),
            "D3D11: ResolveSubresource needs one multisampled source and one single-sample destination"
        );
        return ctx.finish(E_INVALIDARG);
    }
    let (Some(region), Some(target)) = (
        from.region(source_subresource, None),
        to.region(destination_subresource, None),
    ) else {
        return ctx.finish(E_INVALIDARG);
    };
    if region.size != target.size {
        return ctx.finish(E_INVALIDARG);
    }
    if from.gpu_newer || deferred {
        record(
            ctx,
            this,
            Command::ResolveSubresource {
                dest: destination,
                dest_subresource: destination_subresource,
                source,
                source_subresource,
                format,
            },
        )?;
        return ctx.finish(S_OK);
    }
    // The mirror holds one texel's samples contiguously, so the resolved image is
    // the source with its sample axis collapsed. A format whose components cannot
    // be averaged takes sample 0, which is what D3D does for integer and depth
    // formats.
    let samples = usize::try_from(from.samples()).unwrap_or(1).max(1);
    let texel = usize::try_from(ResourceRecord::bytes_per_pixel(from.format).unwrap_or(4))
        .unwrap_or(4)
        .max(1);
    let resolved = from
        .read_region(&region)
        .map(|source| resolve_samples(&source, texel, samples, resolve_rule(from.format)))
        .unwrap_or_default();
    if resolved.is_empty() {
        return ctx.finish(E_INVALIDARG);
    }
    write_texels(ctx, this, destination, target, resolved)?;
    ctx.finish(S_OK)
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
    let kind = ctx
        .state
        .d3d11()
        .query(query)
        .map_or(0, |record| record.kind);
    if data != 0 && size > 0 {
        // Nothing is counted on the GPU. An occlusion query answers "visible",
        // the one answer that makes no guest skip a draw; the statistics
        // queries answer zeros.
        let mut answer = [0_u8; 64];
        let first = match kind {
            QUERY_EVENT | QUERY_OCCLUSION | QUERY_OCCLUSION_PREDICATE => 1,
            QUERY_TIMESTAMP => timestamp(),
            // The frequency of those timestamps; `Disjoint` stays FALSE.
            QUERY_TIMESTAMP_DISJOINT => 1_000_000_000,
            _ => 0,
        };
        answer[..8].copy_from_slice(&first.to_le_bytes());
        let length = usize::try_from(size).unwrap_or(0).min(answer.len());
        crate::guest_memory::write_bytes(&mut *ctx.engine, data, &answer[..length])?;
    }
    ctx.finish(S_OK)
}

/// Nanoseconds since the first timestamp query.
fn timestamp() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let elapsed = START.get_or_init(std::time::Instant::now).elapsed();
    u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX)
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
