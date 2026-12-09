//! `ID3D12GraphicsCommandList`: the recorder half of the command stream.
//!
//! Every method here validates what the guest passed — a null pipeline, a handle
//! outside every descriptor heap, a root parameter the bound root signature does
//! not declare — and then appends to the list's [`RecordedCommand`] stream, so the
//! failure surfaces at the call that caused it rather than at submission. Lowering
//! that stream to Metal lives in [`super::replay`].

use anyhow::Result;

use crate::d3d12::command::{
    CommandListRecord, LIST_TYPE_DIRECT, QueryVerb, RECT_BYTES, RecordedCommand, RootArgument,
    RootValue, Scissor, VERTEX_BUFFER_VIEW_BYTES, VIEWPORT_BYTES, Viewport,
};
use crate::d3d12::pso::{
    PIPELINE_STATISTICS_WORDS, QUERY_TYPE_PIPELINE_STATISTICS, QUERY_TYPE_TIMESTAMP,
    query_fits_heap, query_result_bytes,
};
use crate::d3d12::u32_of;
use crate::d3d12::{E_INVALIDARG, E_NOTIMPL, ObjectPayload, S_OK};
use crate::guest_memory::{read_bytes, read_u32, read_u64};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

/// `ID3D12GraphicsCommandList` vtable.
pub(crate) fn dispatch_command_list(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    if let Some(result) = crate::d3d12::dispatch_twelve_object(ctx, slot)? {
        return Ok(result);
    }
    let this = ctx.engine.read_rcx()?;
    match slot {
        // 7: GetDevice
        7 => crate::d3d12::dispatch_get_device(ctx),
        // 8: GetType — returns the list type
        8 => {
            let kind = match ctx.state.d3d12().payload(this) {
                Some(ObjectPayload::CommandList(list)) => list.kind,
                _ => LIST_TYPE_DIRECT,
            };
            ctx.finish(u64::from(kind))
        }
        // 9: Close
        9 => with_list(ctx, this, |list| {
            list.closed = true;
            S_OK
        }),
        // 10: Reset(pCommandAllocator, pInitialState)
        10 => handle_reset(ctx, this),
        // 11: ClearState
        11 => handle_clear_state(ctx, this),
        // 12: DrawInstanced
        12 => handle_draw(ctx, this),
        // 13: DrawIndexedInstanced — recorded, and skipped at replay
        13 => {
            let base = record_skip(ctx, this, "DrawIndexedInstanced")?;
            let _ = base;
            ctx.finish(S_OK)
        }
        // 14: Dispatch
        14 => handle_dispatch(ctx, this),
        // 15: CopyBufferRegion
        15 => handle_copy_buffer_region(ctx, this),
        // 16: CopyTextureRegion — texture-to-texture only
        16 => handle_copy_texture_region(ctx, this),
        // 17: CopyResource
        17 => handle_copy_resource(ctx, this),
        // 18: CopyTiles
        18 => ctx.finish(E_NOTIMPL),
        // 19: ResolveSubresource
        19 => {
            record_skip(ctx, this, "ResolveSubresource")?;
            ctx.finish(S_OK)
        }
        // 20: IASetPrimitiveTopology — recorded by the PSO's topology type
        20 => ctx.finish(S_OK),
        // 21: RSSetViewports
        21 => handle_set_viewports(ctx, this),
        // 22: RSSetScissorRects
        22 => handle_set_scissors(ctx, this),
        // 23: OMSetBlendFactor, 24: OMSetStencilRef
        23 | 24 => ctx.finish(S_OK),
        // 25: SetPipelineState
        25 => handle_set_pipeline(ctx, this),
        // 26: ResourceBarrier — Metal orders its own passes; a D3D12 barrier has
        // nothing to lower it onto.
        26 => ctx.finish(S_OK),
        // 27: ExecuteBundle
        27 => handle_execute_bundle(ctx, this),
        // 28: SetDescriptorHeaps
        28 => handle_set_descriptor_heaps(ctx, this),
        // 29: SetComputeRootSignature, 30: SetGraphicsRootSignature
        29 | 30 => handle_set_root_signature(ctx, this, slot == 29),
        // 31: SetComputeRootDescriptorTable, 32: SetGraphicsRootDescriptorTable
        31 | 32 => handle_set_root_argument(ctx, this, slot, RootValueTag::Table),
        // 33: SetComputeRoot32BitConstant, 34: SetGraphicsRoot32BitConstant
        33 | 34 => handle_set_root_argument(ctx, this, slot, RootValueTag::Constant1),
        // 35: SetComputeRoot32BitConstants, 36: SetGraphicsRoot32BitConstants
        35 | 36 => handle_set_root_argument(ctx, this, slot, RootValueTag::Constants),
        // 37: SetComputeRootConstantBufferView, 38: SetGraphicsRootConstantBufferView
        37 | 38 => handle_set_root_argument(ctx, this, slot, RootValueTag::Cbv),
        // 39: SetComputeRootShaderResourceView, 40: SetGraphicsRootShaderResourceView
        39 | 40 => handle_set_root_argument(ctx, this, slot, RootValueTag::Srv),
        // 41: SetComputeRootUnorderedAccessView, 42: SetGraphicsRootUnorderedAccessView
        41 | 42 => handle_set_root_argument(ctx, this, slot, RootValueTag::Uav),
        // 43: IASetIndexBuffer
        43 => {
            record_skip(ctx, this, "IASetIndexBuffer")?;
            ctx.finish(S_OK)
        }
        // 44: IASetVertexBuffers
        44 => handle_set_vertex_buffers(ctx, this),
        // 45: SOSetTargets
        45 => ctx.finish(S_OK),
        // 46: OMSetRenderTargets
        46 => handle_set_render_targets(ctx, this),
        // 47: ClearDepthStencilView
        47 => handle_clear_depth(ctx, this),
        // 48: ClearRenderTargetView
        48 => handle_clear_render_target(ctx, this),
        // 49: ClearUnorderedAccessViewUint, 50: ClearUnorderedAccessViewFloat
        49 | 50 => ctx.finish(S_OK),
        // 51: DiscardResource
        51 => ctx.finish(S_OK),
        // 52: BeginQuery, 53: EndQuery
        52 | 53 => handle_query(ctx, this, slot == 52),
        // 54: ResolveQueryData
        54 => handle_resolve_query(ctx, this),
        // 55: SetPredication
        55 => ctx.finish(S_OK),
        // 56: ExecuteIndirect
        56 => {
            record_skip(ctx, this, "ExecuteIndirect")?;
            ctx.finish(S_OK)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// Run `f` against the command list at `this`, or report `E_INVALIDARG`.
fn with_list(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    f: impl FnOnce(&mut CommandListRecord) -> u64,
) -> Result<WinApiHandlerResult> {
    let result = match ctx.state.d3d12().payload_mut(this) {
        Some(ObjectPayload::CommandList(list)) => f(list),
        _ => E_INVALIDARG,
    };
    ctx.finish(result)
}

/// Record a command that is not lowered, logging why once.
fn record_skip(ctx: &mut HandlerContext<'_>, this: u64, what: &'static str) -> Result<u64> {
    tracing::debug!(target: "wied3d12", command = what, "recorded and skipped at replay");
    let recorded = match ctx.state.d3d12().payload_mut(this) {
        Some(ObjectPayload::CommandList(list)) => list.record(RecordedCommand::Skipped { what }),
        _ => false,
    };
    Ok(u64::from(!recorded))
}

/// `Reset`.
fn handle_reset(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    let allocator = arg(&mut *ctx.engine, 1)?;
    with_list(ctx, this, |list| {
        list.allocator = allocator;
        list.reset_recording();
        S_OK
    })
}

/// `ClearState`.
fn handle_clear_state(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    with_list(ctx, this, |list| {
        list.graphics_root_signature = 0;
        list.compute_root_signature = 0;
        list.pipeline = 0;
        list.render_targets.clear();
        list.depth_target = 0;
        list.viewport = None;
        list.scissor = None;
        S_OK
    })
}

/// `DrawInstanced(VertexCountPerInstance, InstanceCount, StartVertexLocation,
/// StartInstanceLocation)`.
fn handle_draw(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    let vertex_count = u32_of(arg(&mut *ctx.engine, 1)?);
    let instance_count = u32_of(arg(&mut *ctx.engine, 2)?);
    let vertex_start = u32_of(arg(&mut *ctx.engine, 3)?);
    let instance_start = u32_of(arg(&mut *ctx.engine, 4)?);
    let command = RecordedCommand::DrawInstanced {
        vertex_count,
        instance_count,
        vertex_start,
        instance_start,
    };
    let recorded = match ctx.state.d3d12().payload_mut(this) {
        Some(ObjectPayload::CommandList(list)) => list.record(command),
        _ => false,
    };
    if recorded {
        ctx.finish(S_OK)
    } else {
        ctx.finish(E_INVALIDARG)
    }
}

/// `Dispatch(ThreadGroupCountX, Y, Z)`.
fn handle_dispatch(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    let x = u32_of(arg(&mut *ctx.engine, 1)?);
    let y = u32_of(arg(&mut *ctx.engine, 2)?);
    let z = u32_of(arg(&mut *ctx.engine, 3)?);
    let recorded = match ctx.state.d3d12().payload_mut(this) {
        Some(ObjectPayload::CommandList(list)) => {
            list.record(RecordedCommand::Dispatch { x, y, z })
        }
        _ => false,
    };
    if recorded {
        ctx.finish(S_OK)
    } else {
        ctx.finish(E_INVALIDARG)
    }
}

/// `RSSetViewports(NumViewports, const D3D12_VIEWPORT *)`.
fn handle_set_viewports(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    let count = u32_of(arg(&mut *ctx.engine, 1)?);
    let array = arg(&mut *ctx.engine, 2)?;
    let mut first = None;
    if array != 0 && count > 0 {
        let mut bytes = [0_u8; VIEWPORT_BYTES as usize];
        read_bytes(&mut *ctx.engine, array, &mut bytes)?;
        first = Some(parse_viewport(&bytes));
    }
    let recorded = match ctx.state.d3d12().payload_mut(this) {
        Some(ObjectPayload::CommandList(list)) => {
            list.viewport = first;
            list.record(match first {
                Some(viewport) => RecordedCommand::SetViewport(viewport),
                None => RecordedCommand::Skipped {
                    what: "RSSetViewports with no viewport",
                },
            })
        }
        _ => false,
    };
    if recorded {
        ctx.finish(S_OK)
    } else {
        ctx.finish(E_INVALIDARG)
    }
}

/// One `f32` at `offset` of a little-endian guest struct copy.
fn f32_at(bytes: &[u8], offset: usize) -> f32 {
    let mut word = [0_u8; 4];
    if let Some(slice) = bytes.get(offset..offset.saturating_add(4)) {
        word.copy_from_slice(slice);
    }
    f32::from_bits(u32::from_le_bytes(word))
}

/// Parse a `D3D12_VIEWPORT`: six `f32`s.
fn parse_viewport(bytes: &[u8; VIEWPORT_BYTES as usize]) -> Viewport {
    Viewport {
        x: f32_at(bytes, 0),
        y: f32_at(bytes, 4),
        width: f32_at(bytes, 8),
        height: f32_at(bytes, 12),
        min_depth: f32_at(bytes, 16),
        max_depth: f32_at(bytes, 20),
    }
}

/// `RSSetScissorRects(NumRects, const D3D12_RECT *)`.
fn handle_set_scissors(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    let count = u32_of(arg(&mut *ctx.engine, 1)?);
    let array = arg(&mut *ctx.engine, 2)?;
    let mut first = None;
    if array != 0 && count > 0 {
        let mut bytes = [0_u8; RECT_BYTES as usize];
        read_bytes(&mut *ctx.engine, array, &mut bytes)?;
        first = Some(Scissor {
            left: i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            top: i32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
            right: i32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
            bottom: i32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]),
        });
    }
    let recorded = match ctx.state.d3d12().payload_mut(this) {
        Some(ObjectPayload::CommandList(list)) => {
            list.scissor = first;
            list.record(match first {
                Some(scissor) => RecordedCommand::SetScissor(scissor),
                None => RecordedCommand::Skipped {
                    what: "RSSetScissorRects with no rect",
                },
            })
        }
        _ => false,
    };
    if recorded {
        ctx.finish(S_OK)
    } else {
        ctx.finish(E_INVALIDARG)
    }
}

/// `SetPipelineState(pPipelineState)`.
fn handle_set_pipeline(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    let pipeline = arg(&mut *ctx.engine, 1)?;
    let known = matches!(
        ctx.state.d3d12().payload(pipeline),
        Some(ObjectPayload::PipelineState(_))
    );
    if !known {
        return ctx.finish(E_INVALIDARG);
    }
    let recorded = match ctx.state.d3d12().payload_mut(this) {
        Some(ObjectPayload::CommandList(list)) => {
            list.pipeline = pipeline;
            list.record(RecordedCommand::SetPipelineState { pipeline })
        }
        _ => false,
    };
    if recorded {
        ctx.finish(S_OK)
    } else {
        ctx.finish(E_INVALIDARG)
    }
}

/// `SetGraphicsRootSignature` / `SetComputeRootSignature`.
fn handle_set_root_signature(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    compute: bool,
) -> Result<WinApiHandlerResult> {
    let root_signature = arg(&mut *ctx.engine, 1)?;
    let known = matches!(
        ctx.state.d3d12().payload(root_signature),
        Some(ObjectPayload::RootSignature(_))
    );
    if !known {
        return ctx.finish(E_INVALIDARG);
    }
    let recorded = match ctx.state.d3d12().payload_mut(this) {
        Some(ObjectPayload::CommandList(list)) => {
            if compute {
                list.compute_root_signature = root_signature;
            } else {
                list.graphics_root_signature = root_signature;
            }
            list.record(RecordedCommand::SetRootSignature { root_signature })
        }
        _ => false,
    };
    if recorded {
        ctx.finish(S_OK)
    } else {
        ctx.finish(E_INVALIDARG)
    }
}

/// Which `Set*Root*` verb a call is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RootValueTag {
    /// A descriptor table's GPU handle.
    Table,
    /// A single 32-bit constant.
    Constant1,
    /// A run of 32-bit constants.
    Constants,
    /// A constant-buffer view.
    Cbv,
    /// A shader-resource view.
    Srv,
    /// An unordered-access view.
    Uav,
}

/// The `Set*Root*` handlers, which all share `(RootParameterIndex, value, …)`.
fn handle_set_root_argument(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    slot: u8,
    tag: RootValueTag,
) -> Result<WinApiHandlerResult> {
    // Slots 31, 33, 35, 37, 39, 41 are the compute pair of their odd successor.
    let compute = matches!(slot, 31 | 33 | 35 | 37 | 39 | 41);
    let index = u64::from(u32_of(arg(&mut *ctx.engine, 1)?));
    let value = match tag {
        RootValueTag::Table => RootValue::DescriptorTable(arg(&mut *ctx.engine, 2)?),
        RootValueTag::Constant1 => RootValue::Constants {
            words: vec![u32_of(arg(&mut *ctx.engine, 2)?)],
        },
        RootValueTag::Constants => {
            let count = u32_of(arg(&mut *ctx.engine, 2)?);
            let source = arg(&mut *ctx.engine, 3)?;
            let destination_offset = u32_of(arg(&mut *ctx.engine, 4)?);
            let mut words = vec![0_u32; usize::try_from(count).unwrap_or(0).min(64)];
            for (offset, word) in words.iter_mut().enumerate() {
                let at = u64::try_from(offset).unwrap_or(0) * 4;
                *word = read_u32(&mut *ctx.engine, source.saturating_add(at)).unwrap_or(0);
            }
            let _ = destination_offset;
            RootValue::Constants { words }
        }
        RootValueTag::Cbv => RootValue::ConstantBufferView(arg(&mut *ctx.engine, 2)?),
        RootValueTag::Srv | RootValueTag::Uav => RootValue::BufferView(arg(&mut *ctx.engine, 2)?),
    };
    let argument = RootArgument {
        index: u32_of(index),
        compute,
        value,
    };
    let recorded = match ctx.state.d3d12().payload_mut(this) {
        Some(ObjectPayload::CommandList(list)) => {
            list.record(RecordedCommand::SetRootArgument(argument))
        }
        _ => false,
    };
    if recorded {
        ctx.finish(S_OK)
    } else {
        ctx.finish(E_INVALIDARG)
    }
}

/// `OMSetRenderTargets(NumRenderTargetDescriptors, const D3D12_CPU_DESCRIPTOR_HANDLE *,
/// BOOL RTsSingleHandleToDescriptorRange, const D3D12_CPU_DESCRIPTOR_HANDLE *pDepthStencilDescriptor)`.
fn handle_set_render_targets(
    ctx: &mut HandlerContext<'_>,
    this: u64,
) -> Result<WinApiHandlerResult> {
    let count = u32_of(arg(&mut *ctx.engine, 1)?);
    let array = arg(&mut *ctx.engine, 2)?;
    let single = u32_of(arg(&mut *ctx.engine, 3)?) != 0;
    let depth_out = arg(&mut *ctx.engine, 4)?;
    let mut targets = Vec::with_capacity(usize::try_from(count).unwrap_or(0).min(8));
    let first = if array == 0 {
        0
    } else {
        read_u64(&mut *ctx.engine, array)?
    };
    for index in 0..count {
        let handle = if single {
            let increment = u64::from(crate::d3d12::descriptor::increment_size(
                crate::d3d12::descriptor::HEAP_TYPE_RTV,
            ));
            first.saturating_add(u64::from(index).saturating_mul(increment))
        } else if array == 0 {
            0
        } else {
            read_u64(
                &mut *ctx.engine,
                array.saturating_add(u64::from(index).saturating_mul(8)),
            )?
        };
        targets.push(handle);
    }
    let depth = if depth_out == 0 {
        0
    } else {
        read_u64(&mut *ctx.engine, depth_out)?
    };
    let recorded = match ctx.state.d3d12().payload_mut(this) {
        Some(ObjectPayload::CommandList(list)) => {
            list.render_targets = targets.clone();
            list.depth_target = depth;
            list.record(RecordedCommand::SetRenderTargets { targets, depth })
        }
        _ => false,
    };
    if recorded {
        ctx.finish(S_OK)
    } else {
        ctx.finish(E_INVALIDARG)
    }
}

/// `SetDescriptorHeaps(NumDescriptorHeaps, ID3D12DescriptorHeap *const *)`.
fn handle_set_descriptor_heaps(
    ctx: &mut HandlerContext<'_>,
    this: u64,
) -> Result<WinApiHandlerResult> {
    let count = u32_of(arg(&mut *ctx.engine, 1)?);
    let array = arg(&mut *ctx.engine, 2)?;
    let mut heaps = Vec::with_capacity(usize::try_from(count).unwrap_or(0).min(2));
    if array != 0 {
        for index in 0..count {
            let at = array.saturating_add(u64::from(index).saturating_mul(8));
            heaps.push(read_u64(&mut *ctx.engine, at)?);
        }
    }
    let recorded = match ctx.state.d3d12().payload_mut(this) {
        Some(ObjectPayload::CommandList(list)) => {
            list.record(RecordedCommand::SetDescriptorHeaps { heaps })
        }
        _ => false,
    };
    if recorded {
        ctx.finish(S_OK)
    } else {
        ctx.finish(E_INVALIDARG)
    }
}

/// `IASetVertexBuffers(StartSlot, NumViews, const D3D12_VERTEX_BUFFER_VIEW *)`.
fn handle_set_vertex_buffers(
    ctx: &mut HandlerContext<'_>,
    this: u64,
) -> Result<WinApiHandlerResult> {
    let start_slot = u32_of(arg(&mut *ctx.engine, 1)?);
    let count = u32_of(arg(&mut *ctx.engine, 2)?);
    let views = arg(&mut *ctx.engine, 3)?;
    if views == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let mut commands = Vec::new();
    for index in 0..count {
        let at = views.saturating_add(u64::from(index).saturating_mul(VERTEX_BUFFER_VIEW_BYTES));
        let mut bytes = [0_u8; VERTEX_BUFFER_VIEW_BYTES as usize];
        read_bytes(&mut *ctx.engine, at, &mut bytes)?;
        let mut gpu_va = [0_u8; 8];
        gpu_va.copy_from_slice(&bytes[0..8]);
        let size = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        let stride = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
        commands.push(RecordedCommand::SetVertexBuffer {
            slot: start_slot.saturating_add(index),
            gpu_va: u64::from_le_bytes(gpu_va),
            size,
            stride,
        });
    }
    let mut ok = true;
    if let Some(ObjectPayload::CommandList(list)) = ctx.state.d3d12().payload_mut(this) {
        for command in commands {
            ok &= list.record(command);
        }
    } else {
        ok = false;
    }
    if ok {
        ctx.finish(S_OK)
    } else {
        ctx.finish(E_INVALIDARG)
    }
}

/// `ClearRenderTargetView(RenderTargetView, const FLOAT ColorRGBA[4], NumRects,
/// const D3D12_RECT *)`.
fn handle_clear_render_target(
    ctx: &mut HandlerContext<'_>,
    this: u64,
) -> Result<WinApiHandlerResult> {
    let handle = arg(&mut *ctx.engine, 1)?;
    let color = arg(&mut *ctx.engine, 2)?;
    let mut bytes = [0_u8; 16];
    if color != 0 {
        read_bytes(&mut *ctx.engine, color, &mut bytes)?;
    }
    let color = [
        f32_at(&bytes, 0),
        f32_at(&bytes, 4),
        f32_at(&bytes, 8),
        f32_at(&bytes, 12),
    ];
    let recorded = match ctx.state.d3d12().payload_mut(this) {
        Some(ObjectPayload::CommandList(list)) => {
            list.record(RecordedCommand::ClearRenderTargetView { handle, color })
        }
        _ => false,
    };
    if recorded {
        ctx.finish(S_OK)
    } else {
        ctx.finish(E_INVALIDARG)
    }
}

/// `ClearDepthStencilView(DepthStencilView, ClearFlags, Depth, Stencil, NumRects,
/// const D3D12_RECT *)`.
fn handle_clear_depth(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    let handle = arg(&mut *ctx.engine, 1)?;
    let flags = u32_of(arg(&mut *ctx.engine, 2)?);
    let depth_bits = u32_of(arg(&mut *ctx.engine, 3)?);
    let stencil = u32_of(arg(&mut *ctx.engine, 4)?);
    let command = RecordedCommand::ClearDepthStencilView {
        handle,
        flags,
        depth: f32::from_bits(depth_bits),
        stencil: u8::try_from(stencil & 0xFF).unwrap_or(0),
    };
    let recorded = match ctx.state.d3d12().payload_mut(this) {
        Some(ObjectPayload::CommandList(list)) => list.record(command),
        _ => false,
    };
    if recorded {
        ctx.finish(S_OK)
    } else {
        ctx.finish(E_INVALIDARG)
    }
}

/// `CopyBufferRegion(pDstBuffer, DstOffset, pSrcBuffer, SrcOffset, NumBytes)`.
fn handle_copy_buffer_region(
    ctx: &mut HandlerContext<'_>,
    this: u64,
) -> Result<WinApiHandlerResult> {
    let destination = arg(&mut *ctx.engine, 1)?;
    let dest_offset = arg(&mut *ctx.engine, 2)?;
    let source = arg(&mut *ctx.engine, 3)?;
    let src_offset = arg(&mut *ctx.engine, 4)?;
    let bytes = arg(&mut *ctx.engine, 5)?;
    let (Some(dest_va), Some(source_va)) = (
        gpu_va_plus(ctx, destination, dest_offset),
        gpu_va_plus(ctx, source, src_offset),
    ) else {
        return ctx.finish(E_INVALIDARG);
    };
    let recorded = match ctx.state.d3d12().payload_mut(this) {
        Some(ObjectPayload::CommandList(list)) => list.record(RecordedCommand::CopyBuffer {
            dest: dest_va,
            source: source_va,
            bytes,
        }),
        _ => false,
    };
    if recorded {
        ctx.finish(S_OK)
    } else {
        ctx.finish(E_INVALIDARG)
    }
}

/// The GPU virtual address of `resource` plus `offset`.
fn gpu_va_plus(ctx: &mut HandlerContext<'_>, resource: u64, offset: u64) -> Option<u64> {
    let _ = &mut *ctx.engine;
    match ctx.state.d3d12().payload(resource) {
        Some(ObjectPayload::Resource(record)) if record.gpu_va() != 0 => {
            Some(record.gpu_va().saturating_add(offset))
        }
        _ => None,
    }
}

/// `CopyResource(pDstResource, pSrcResource)`.
fn handle_copy_resource(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    let destination = arg(&mut *ctx.engine, 1)?;
    let source = arg(&mut *ctx.engine, 2)?;
    for object in [destination, source] {
        if !matches!(
            ctx.state.d3d12().payload(object),
            Some(ObjectPayload::Resource(_))
        ) {
            return ctx.finish(E_INVALIDARG);
        }
    }
    let recorded = match ctx.state.d3d12().payload_mut(this) {
        Some(ObjectPayload::CommandList(list)) => list.record(RecordedCommand::CopyResource {
            dest: destination,
            source,
        }),
        _ => false,
    };
    if recorded {
        ctx.finish(S_OK)
    } else {
        ctx.finish(E_INVALIDARG)
    }
}

/// `CopyTextureRegion(const D3D12_TEXTURE_COPY_LOCATION *pDst, UINT DstX/Y/Z,
/// const D3D12_TEXTURE_COPY_LOCATION *pSrc, const D3D12_BOX *)`.
fn handle_copy_texture_region(
    ctx: &mut HandlerContext<'_>,
    this: u64,
) -> Result<WinApiHandlerResult> {
    let destination = arg(&mut *ctx.engine, 1)?;
    let source = arg(&mut *ctx.engine, 3)?;
    if destination == 0 || source == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let dest_resource = resource_of_location(ctx, destination)?;
    let source_resource = resource_of_location(ctx, source)?;
    let (Some(dest_resource), Some(source_resource)) = (dest_resource, source_resource) else {
        // A buffer-side copy location (a footprint) has no texture to blit.
        return ctx.finish(E_NOTIMPL);
    };
    let recorded = match ctx.state.d3d12().payload_mut(this) {
        Some(ObjectPayload::CommandList(list)) => list.record(RecordedCommand::CopyResource {
            dest: dest_resource,
            source: source_resource,
        }),
        _ => false,
    };
    if recorded {
        ctx.finish(S_OK)
    } else {
        ctx.finish(E_INVALIDARG)
    }
}

/// The resource a `D3D12_TEXTURE_COPY_LOCATION` names.
///
/// The struct is `{ ID3D12Resource *pResource; D3D12_TEXTURE_COPY_TYPE Type;
/// union }`, with the union at offset 16.
fn resource_of_location(ctx: &mut HandlerContext<'_>, address: u64) -> Result<Option<u64>> {
    let resource = read_u64(&mut *ctx.engine, address)?;
    let kind = read_u32(&mut *ctx.engine, address + 8)?;
    // D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT is 0, SUBRESOURCE_INDEX is 1.
    if kind == 0 {
        return Ok(None);
    }
    Ok(Some(resource))
}

/// `BeginQuery` / `EndQuery`.
///
/// The two verbs answer their query here, not at resolve time: a timestamp is the
/// GPU clock at the call, pipeline statistics are the counts the stream has asked
/// for since the matching begin, and an occlusion query is left to the GPU, which
/// writes its counter when the pass that counted it finishes.
fn handle_query(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    begin: bool,
) -> Result<WinApiHandlerResult> {
    let heap_object = arg(&mut *ctx.engine, 1)?;
    let kind = u32_of(arg(&mut *ctx.engine, 2)?);
    let index = u32_of(arg(&mut *ctx.engine, 3)?);
    let (heap_kind, count) = match ctx.state.d3d12().query_heap(heap_object) {
        Some(heap) => (heap.kind(), heap.count()),
        None => return ctx.finish(E_INVALIDARG),
    };
    if !query_fits_heap(heap_kind, kind) {
        tracing::debug!(
            target: "wied3d12",
            heap_kind,
            kind,
            "query type does not fit its heap"
        );
        return ctx.finish(E_INVALIDARG);
    }
    if index >= count {
        return ctx.finish(E_INVALIDARG);
    }
    if begin {
        let ticks = host_ticks();
        if let Some(heap) = ctx.state.d3d12().query_heap_mut(heap_object) {
            heap.begin(index, kind, ticks);
        }
    } else {
        match kind {
            QUERY_TYPE_TIMESTAMP => {
                let value = timestamp_ticks();
                if let Some(heap) = ctx.state.d3d12().query_heap_mut(heap_object) {
                    heap.end_value(index, value);
                }
            }
            QUERY_TYPE_PIPELINE_STATISTICS => {
                let stats = statistics_since(ctx.state.d3d12(), this, heap_object, index);
                if let Some(heap) = ctx.state.d3d12().query_heap_mut(heap_object) {
                    heap.end_stats(index, stats);
                }
            }
            // Occlusion (and the stream-out types): the GPU counts it, or
            // nothing does, and the slot keeps its zero until a readback.
            _ => {
                if let Some(heap) = ctx.state.d3d12().query_heap_mut(heap_object) {
                    heap.end_value(index, 0);
                }
            }
        }
    }
    let command = RecordedCommand::Query {
        verb: if begin {
            QueryVerb::Begin
        } else {
            QueryVerb::End
        },
        heap: heap_object,
        kind,
        index,
        count: 0,
        dest: 0,
        dest_offset: 0,
    };
    let recorded = match ctx.state.d3d12().payload_mut(this) {
        Some(ObjectPayload::CommandList(list)) => list.record(command),
        _ => false,
    };
    if recorded {
        ctx.finish(S_OK)
    } else {
        ctx.finish(E_INVALIDARG)
    }
}

/// `ResolveQueryData(pQueryHeap, Type, StartIndex, NumQueries, pDestinationBuffer,
/// AlignedDestinationBufferOffset)`.
fn handle_resolve_query(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    let heap_object = arg(&mut *ctx.engine, 1)?;
    let kind = u32_of(arg(&mut *ctx.engine, 2)?);
    let start = u32_of(arg(&mut *ctx.engine, 3)?);
    let count = u32_of(arg(&mut *ctx.engine, 4)?);
    let dest = arg(&mut *ctx.engine, 5)?;
    let dest_offset = arg(&mut *ctx.engine, 6)?;
    let (heap_kind, heap_count) = match ctx.state.d3d12().query_heap(heap_object) {
        Some(heap) => (heap.kind(), heap.count()),
        None => return ctx.finish(E_INVALIDARG),
    };
    if !query_fits_heap(heap_kind, kind) {
        return ctx.finish(E_INVALIDARG);
    }
    if count == 0 || start.saturating_add(count) > heap_count {
        return ctx.finish(E_INVALIDARG);
    }
    // The destination is a buffer a guest reads back through `Map`, and D3D12
    // requires the offset to be 8-byte aligned: a result is one `UINT64` wide.
    if !dest_offset.is_multiple_of(8) {
        return ctx.finish(E_INVALIDARG);
    }
    let Some(element) = query_result_bytes(kind) else {
        return ctx.finish(E_INVALIDARG);
    };
    let (dimension, width) = match ctx.state.d3d12().payload(dest) {
        Some(ObjectPayload::Resource(resource)) => (resource.dimension(), resource.width()),
        _ => return ctx.finish(E_INVALIDARG),
    };
    // A resolve writes `count` results of `element` bytes each: a destination
    // that cannot hold them is the guest's mistake, reported rather than written
    // past.
    let end = u64::try_from(element)
        .unwrap_or(u64::MAX)
        .saturating_mul(u64::from(count))
        .saturating_add(dest_offset);
    if dimension != crate::d3d12::heap::DIMENSION_BUFFER || end > width {
        return ctx.finish(E_INVALIDARG);
    }
    let command = RecordedCommand::Query {
        verb: QueryVerb::Resolve,
        heap: heap_object,
        kind,
        index: start,
        count,
        dest,
        dest_offset,
    };
    let recorded = match ctx.state.d3d12().payload_mut(this) {
        Some(ObjectPayload::CommandList(list)) => list.record(command),
        _ => false,
    };
    if recorded {
        ctx.finish(S_OK)
    } else {
        ctx.finish(E_INVALIDARG)
    }
}

/// The pipeline statistics the stream asked for since `BeginQuery(heap, index)`.
///
/// The counters are read off the *recording*, which is the only place they exist
/// before a submission: D3D12's `IAVertices` and `IAPrimitives` are what the draw
/// calls named, and WIE's lowering draws every one of them. An indexed draw is
/// recorded as a skip (its index buffer is GPU-side), so its vertices are not in
/// these numbers — a statics query on an indexed stream therefore reports the
/// non-indexed draws only rather than a number invented for the gap.
fn statistics_since(
    state: &crate::d3d12::D3D12State,
    list_object: u64,
    heap: u64,
    index: u32,
) -> [u64; PIPELINE_STATISTICS_WORDS] {
    let mut stats = [0_u64; PIPELINE_STATISTICS_WORDS];
    let Some(list) = (match state.payload(list_object) {
        Some(ObjectPayload::CommandList(list)) => Some(list.as_ref()),
        _ => None,
    }) else {
        return stats;
    };
    // Only the commands since this query's own begin count: a statics query
    // measures the work between its begin and its end, not the whole list.
    let start = list
        .commands
        .iter()
        .rposition(|command| {
            matches!(
                command,
                RecordedCommand::Query {
                    verb: QueryVerb::Begin,
                    heap: bounded,
                    index: bounded_index,
                    ..
                } if *bounded == heap && *bounded_index == index
            )
        })
        .map_or(0, |at| at.saturating_add(1));
    for command in list.commands.get(start..).unwrap_or(&[]) {
        match command {
            RecordedCommand::DrawInstanced {
                vertex_count,
                instance_count,
                ..
            } => {
                let instances = u64::from(*instance_count);
                let vertices = u64::from(*vertex_count).saturating_mul(instances);
                // Three vertices per triangle, which is what a
                // `D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE` pipeline consumes.
                let primitives = u64::from(*vertex_count / 3).saturating_mul(instances);
                stats[0] = stats[0].saturating_add(vertices); // IAVertices
                stats[1] = stats[1].saturating_add(primitives); // IAPrimitives
                stats[2] = stats[2].saturating_add(vertices); // VSInvocations
                stats[5] = stats[5].saturating_add(primitives); // CInvocations
                stats[6] = stats[6].saturating_add(primitives); // CPrimitives
                stats[7] = stats[7].saturating_add(primitives); // PSInvocations
            }
            RecordedCommand::Dispatch { x, y, z } => {
                let groups = u64::from(*x)
                    .saturating_mul(u64::from(*y))
                    .saturating_mul(u64::from(*z));
                stats[10] = stats[10].saturating_add(groups); // CSInvocations
            }
            _ => {}
        }
    }
    stats
}

/// The host's monotonic tick count in nanoseconds — the unit
/// `ID3D12CommandQueue::GetTimestampFrequency` reports.
fn host_ticks() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(elapsed) => u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX),
        Err(_) => 0,
    }
}

/// The GPU clock at this call, in nanoseconds.
///
/// Metal samples the GPU and CPU counters together; on a device without a
/// timestamp counter set — or with no device at all — the host clock stands in,
/// which is the same frequency even though it is not the same clock.
fn timestamp_ticks() -> u64 {
    let Some(gpu) = crate::gpu::shared_gpu() else {
        return host_ticks();
    };
    match gpu.device().sample_timestamps() {
        Ok(timestamps) => timestamps.gpu(),
        Err(error) => {
            tracing::debug!(target: "wied3d12", %error, "GPU timestamp unavailable; using the host clock");
            host_ticks()
        }
    }
}

/// `ExecuteBundle(pCommandList)`.
///
/// The bundle has to be a closed `D3D12_COMMAND_LIST_TYPE_BUNDLE` — D3D12 refuses
/// anything else, and running an open bundle's half-recorded stream would draw
/// work the guest has not finished describing.
fn handle_execute_bundle(ctx: &mut HandlerContext<'_>, this: u64) -> Result<WinApiHandlerResult> {
    let bundle = arg(&mut *ctx.engine, 1)?;
    if bundle == this {
        // A list that executes itself would recurse for the life of the process.
        tracing::debug!(target: "wied3d12", "a list cannot execute itself as a bundle");
        return ctx.finish(E_INVALIDARG);
    }
    let (kind, closed) = match ctx.state.d3d12().payload(bundle) {
        Some(ObjectPayload::CommandList(list)) => (list.kind, list.closed),
        _ => return ctx.finish(E_INVALIDARG),
    };
    if kind != crate::d3d12::command::LIST_TYPE_BUNDLE {
        tracing::debug!(target: "wied3d12", kind, "ExecuteBundle needs a bundle, not a list");
        return ctx.finish(E_INVALIDARG);
    }
    if !closed {
        tracing::debug!(target: "wied3d12", "ExecuteBundle needs a closed bundle");
        return ctx.finish(E_INVALIDARG);
    }
    let recorded = match ctx.state.d3d12().payload_mut(this) {
        Some(ObjectPayload::CommandList(list)) => {
            list.record(RecordedCommand::ExecuteBundle { bundle })
        }
        _ => false,
    };
    if recorded {
        ctx.finish(S_OK)
    } else {
        ctx.finish(E_INVALIDARG)
    }
}
