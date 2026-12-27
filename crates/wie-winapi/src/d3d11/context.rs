//! `ID3D11DeviceContext` and `ID3D11CommandList`: the bind sites, the draws and
//! dispatches, and the CPU-side resource traffic (`Map`/`Unmap`,
//! `UpdateSubresource`, copies).
//!
//! # One context, two execution modes
//!
//! A command is built from the bound state a call consumes
//! ([`super::state::Bindings`]) and pushed onto the context's list. An immediate
//! context submits its list to the GPU as the call arrives; a deferred context
//! leaves the commands on the list until `FinishCommandList`, which moves them
//! into an `ID3D11CommandList`, and `ExecuteCommandList` replays them through the
//! target context. There is no second replay path: an immediate draw and a
//! command-list draw are the same command through the same encoder.
//!
//! # Who holds the texels
//!
//! A resource the GPU has written ([`super::state::ResourceRecord::gpu_newer`])
//! has no CPU mirror any more: [`submit`] drops it when the commands go out, and
//! [`sync_mirror`] reads it back when the guest maps or copies it on the CPU.

use anyhow::Result;

use super::commands::{
    copy_resource, copy_subresource_region, execute_command_list, finish_async,
    finish_command_list, get_data, handle_map, handle_unmap, resolve_subresource, shape_of,
    update_subresource, write_texels,
};
use super::state::{Bindings, Command, DrawArgs, ResourceKind, Scissor, ViewKind, Viewport};
use super::{E_INVALIDARG, E_NOTIMPL, E_POINTER, IFACE_COMMAND_LIST, dispatch_child_slots};
use crate::guest_memory::{read_u32, read_u64};
use crate::{HandlerContext, WinApiHandlerResult};

/// A `D3D11_VIEWPORT`: `TopLeftX`, `TopLeftY`, `Width`, `Height`, `MinDepth`,
/// `MaxDepth` — 24 bytes, no padding.
const VIEWPORT_SIZE: u64 = 24;
const VIEWPORT_TOP_LEFT_X: u64 = 0;
const VIEWPORT_TOP_LEFT_Y: u64 = 4;
const VIEWPORT_WIDTH: u64 = 8;
const VIEWPORT_HEIGHT: u64 = 12;
const VIEWPORT_MIN_DEPTH: u64 = 16;
const VIEWPORT_MAX_DEPTH: u64 = 20;

/// A `D3D11_RECT`: `left`, `top`, `right`, `bottom`.
const RECT_SIZE: u64 = 16;

/// `ID3D11DeviceContext` and `ID3D11DeviceContext1`, numbered as `d3d11_1.h`
/// lays out the vtable: 115 slots (`IUnknown`, `ID3D11DeviceChild`, then 108
/// methods), then the 19 `…Context1` additions.
pub(crate) fn dispatch_context(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    if let Some(result) = dispatch_child_slots(ctx, slot, super::IFACE_DEVICE_CONTEXT)? {
        return Ok(result);
    }
    let this = ctx.engine.read_rcx()?;
    match slot {
        // 7: VSSetConstantBuffers(this, StartSlot, NumBuffers, ppConstantBuffers)
        7 => set_buffers(ctx, Stage::Of(0), BindKind::ConstantBuffer),
        // 8: PSSetShaderResources, 25: VSSetShaderResources,
        // 31: GSSetShaderResources, 59: HSSetShaderResources,
        // 63: DSSetShaderResources, 67: CSSetShaderResources
        8 => set_resources(ctx, Stage::Of(1), BindKind::ShaderResource),
        25 => set_resources(ctx, Stage::Of(0), BindKind::ShaderResource),
        31 => set_resources(ctx, Stage::Geometry, BindKind::ShaderResource),
        59 => set_resources(ctx, Stage::Hull, BindKind::ShaderResource),
        63 => set_resources(ctx, Stage::Domain, BindKind::ShaderResource),
        67 => set_resources(ctx, Stage::Of(2), BindKind::ShaderResource),
        // 9: PSSetShader, 11: VSSetShader, 23: GSSetShader, 60: HSSetShader,
        // 64: DSSetShader, 69: CSSetShader
        9 => set_shader(ctx, Stage::Of(1)),
        11 => set_shader(ctx, Stage::Of(0)),
        23 => set_shader(ctx, Stage::Geometry),
        60 => set_shader(ctx, Stage::Hull),
        64 => set_shader(ctx, Stage::Domain),
        69 => set_shader(ctx, Stage::Of(2)),
        // 10: PSSetSamplers, 26: VSSetSamplers, 32: GSSetSamplers,
        // 61: HSSetSamplers, 65: DSSetSamplers, 70: CSSetSamplers
        10 => set_samplers(ctx, Stage::Of(1)),
        26 => set_samplers(ctx, Stage::Of(0)),
        32 => set_samplers(ctx, Stage::Geometry),
        61 => set_samplers(ctx, Stage::Hull),
        65 => set_samplers(ctx, Stage::Domain),
        70 => set_samplers(ctx, Stage::Of(2)),
        // 12: DrawIndexed, 13: Draw, 20: DrawIndexedInstanced, 21: DrawInstanced
        12 => draw(ctx, true, false),
        20 => draw(ctx, true, true),
        13 => draw(ctx, false, false),
        21 => draw(ctx, false, true),
        // 14: Map(this, pResource, Subresource, MapType, MapFlags,
        //     pMappedResource)
        14 => handle_map(ctx),
        // 15: Unmap(this, pResource, Subresource)
        15 => handle_unmap(ctx),
        // 16: PSSetConstantBuffers, 22: GSSetConstantBuffers,
        // 62: HSSetConstantBuffers, 66: DSSetConstantBuffers,
        // 71: CSSetConstantBuffers
        16 => set_buffers(ctx, Stage::Of(1), BindKind::ConstantBuffer),
        22 => set_buffers(ctx, Stage::Geometry, BindKind::ConstantBuffer),
        62 => set_buffers(ctx, Stage::Hull, BindKind::ConstantBuffer),
        66 => set_buffers(ctx, Stage::Domain, BindKind::ConstantBuffer),
        71 => set_buffers(ctx, Stage::Of(2), BindKind::ConstantBuffer),
        // 17: IASetInputLayout
        17 => {
            let layout = ctx.engine.read_rdx()?;
            let this = ctx.engine.read_rcx()?;
            if let Some(context) = ctx.state.d3d11().context_mut(this) {
                context.bindings.input_layout = (layout != 0).then_some(layout);
            }
            ctx.finish(0)
        }
        // 18: IASetVertexBuffers(this, StartSlot, NumBuffers, ppBuffers,
        //     pStrides, pOffsets)
        18 => set_vertex_buffers(ctx),
        // 19: IASetIndexBuffer(this, pIndexBuffer, Format, Offset)
        19 => {
            let buffer = ctx.engine.read_rdx()?;
            let format = u32::try_from(ctx.engine.read_r8()? & 0xffff_ffff).unwrap_or(0);
            let offset = u32::try_from(ctx.engine.read_r9()? & 0xffff_ffff).unwrap_or(0);
            if let Some(context) = ctx.state.d3d11().context_mut(this) {
                context.bindings.index_buffer = (buffer != 0).then_some((buffer, format, offset));
            }
            ctx.finish(0)
        }
        // 24: IASetPrimitiveTopology
        24 => {
            let topology = u32::try_from(ctx.engine.read_rdx()? & 0xffff_ffff).unwrap_or(0);
            if let Some(context) = ctx.state.d3d11().context_mut(this) {
                context.bindings.topology = topology;
            }
            ctx.finish(0)
        }
        // 27: Begin(this, pAsync), 28: End(this, pAsync)
        27 => finish_async(ctx),
        28 => finish_async(ctx),
        // 29: GetData(this, pAsync, pData, DataSize, GetDataFlags)
        29 => get_data(ctx),
        // 30: SetPredication
        30 => Ok(ctx.finish(0)?),
        // 33: OMSetRenderTargets(this, NumViews, ppRenderTargetViews,
        //     pDepthStencilView)
        33 => set_render_targets(ctx),
        // 34: OMSetRenderTargetsAndUnorderedAccessViews
        34 => set_render_targets_and_uavs(ctx),
        // 35: OMSetBlendState(this, pBlendState, BlendFactor[4], SampleMask)
        35 => {
            let state = ctx.engine.read_rdx()?;
            let factor = ctx.engine.read_r8()?;
            let mut blend_factor = [1.0_f32; 4];
            if factor != 0 {
                for (index, slot) in blend_factor.iter_mut().enumerate() {
                    let address = factor.saturating_add(u64::try_from(index).unwrap_or(0) * 4);
                    *slot = f32::from_bits(read_u32(&mut *ctx.engine, address)?);
                }
            }
            if let Some(context) = ctx.state.d3d11().context_mut(this) {
                context.bindings.blend_state = (state != 0).then_some(state);
                context.bindings.blend_factor = blend_factor;
            }
            ctx.finish(0)
        }
        // 36: OMSetDepthStencilState(this, pDepthStencilState, StencilRef)
        36 => {
            let state = ctx.engine.read_rdx()?;
            let reference = low(ctx.engine.read_r8()?);
            if let Some(context) = ctx.state.d3d11().context_mut(this) {
                context.bindings.depth_stencil_state = (state != 0).then_some(state);
                context.bindings.stencil_ref = reference;
            }
            ctx.finish(0)
        }
        // 37: SOSetTargets
        37 => Ok(ctx.finish(0)?),
        // 38: DrawAuto — expands to the vertex count a stream-output pass wrote,
        //     which WIE does not model.
        38 => Ok(ctx.finish(0)?),
        // 39: DrawIndexedInstancedIndirect, 40: DrawInstancedIndirect
        39 | 40 => draw_indirect(ctx, slot == 39),
        // 41: Dispatch(this, X, Y, Z)
        41 => dispatch(ctx),
        // 42: DispatchIndirect(this, pBufferForArgs, AlignedByteOffsetForArgs)
        42 => dispatch_indirect(ctx),
        // 43: RSSetState
        43 => {
            let state = ctx.engine.read_rdx()?;
            if let Some(context) = ctx.state.d3d11().context_mut(this) {
                context.bindings.rasterizer_state = (state != 0).then_some(state);
            }
            ctx.finish(0)
        }
        // 44: RSSetViewports(this, NumViewports, pViewports)
        44 => set_viewports(ctx),
        // 45: RSSetScissorRects(this, NumRects, pRects)
        45 => set_scissor_rects(ctx),
        // 46: CopySubresourceRegion(this, pDstResource, DstSubresource,
        //     DstX, DstY, DstZ, pSrcResource, SrcSubresource, pSrcBox)
        46 => copy_subresource_region(ctx),
        // 47: CopyResource(this, pDstResource, pSrcResource)
        47 => copy_resource(ctx),
        // 48: UpdateSubresource(this, pDstResource, DstSubresource, pDstBox,
        //     pSrcData, SrcRowPitch, SrcDepthPitch)
        48 => update_subresource(ctx),
        // 49: CopyStructureCount
        49 => Ok(ctx.finish(0)?),
        // 50: ClearRenderTargetView(this, pRenderTargetView, ColorRGBA[4])
        50 => clear_render_target(ctx),
        // 51: ClearUnorderedAccessViewUint, 52: …Float
        51 | 52 => clear_unordered_access(ctx),
        // 53: ClearDepthStencilView(this, pDepthStencilView, ClearFlags,
        //     Depth, Stencil)
        53 => clear_depth_stencil(ctx),
        // 54: GenerateMips(this, pShaderResourceView)
        54 => generate_mips(ctx),
        // 55: SetResourceMinLOD, 56: GetResourceMinLOD
        55 => Ok(ctx.finish(0)?),
        56 => {
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            crate::guest_memory::write_u32(&mut *ctx.engine, out, 0)?;
            ctx.finish(0)
        }
        // 57: ResolveSubresource(this, pDstResource, DstSubresource,
        //     pSrcResource, SrcSubresource, Format)
        57 => resolve_subresource(ctx),
        // 58: ExecuteCommandList(this, pCommandList, RestoreContextState)
        58 => execute_command_list(ctx),
        // 68: CSSetUnorderedAccessViews
        68 => set_unordered_access(ctx),
        // 72–109: the `*Get*` mirrors, which WIE does not answer.
        // 110: ClearState, 111: Flush
        110 => {
            if let Some(context) = ctx.state.d3d11().context_mut(this) {
                context.bindings = Bindings::default();
            }
            ctx.finish(0)
        }
        111 => {
            submit_pending(ctx, this)?;
            ctx.finish(0)
        }
        // 112: GetType, 113: GetContextFlags
        112 => ctx.finish(0),
        113 => ctx.finish(0),
        // 114: FinishCommandList(this, RestoreDeferredContextState,
        //      ppCommandList)
        114 => finish_command_list(ctx),
        // The nineteen `ID3D11DeviceContext1` slots. A guest that
        // `QueryInterface`s for `…Context1` gets this same object, so the
        // methods it adds have to exist: ANGLE's device-context1 upload path
        // calls `UpdateSubresource1` and `DiscardResource` before
        // `eglInitialize` returns, and a vtable that stopped at `…Context` made
        // those a call through NULL.
        //
        // 115: CopySubresourceRegion1 — the eight leading arguments are
        //      `CopySubresourceRegion`'s; `CopyFlags` only selects a faster
        //      copy for a region the caller promises to overwrite whole, which
        //      the plain copy already produces.
        115 => copy_subresource_region(ctx),
        // 116: UpdateSubresource1(this, pDstResource, DstSubresource,
        //      pDstBox, pSrcData, SrcRowPitch, SrcDepthPitch, CopyFlags)
        116 => update_subresource(ctx),
        // 117: DiscardResource(this, pResource), 118: DiscardView(this, pView),
        // 133: DiscardView1(this, pView, pRects, NumRects)
        //
        // A discard is a promise that the previous contents are unwanted, not a
        // request to erase them: keeping the CPU mirror is one of the two
        // outcomes D3D11 allows, and the only one a later read can act on.
        117 | 118 | 133 => ctx.finish(0),
        // 119–124: `{VS,HS,DS,GS,PS,CS}SetConstantBuffers1(this, StartSlot,
        //      NumBuffers, ppConstantBuffers, pFirstConstant, pNumConstants)`
        //
        // The same first four arguments as the `…SetConstantBuffers` slot, plus
        // a window into each buffer. The window's start is honoured as a bind
        // offset (Qt's RHI packs many uniform blocks into one buffer and
        // `CheckFeatureSupport` advertises `ConstantBufferOffsetting`); its
        // length only bounds what the shader may read, which it never exceeds.
        119 => set_constant_buffers1(ctx, Stage::Of(0)),
        120 => set_constant_buffers1(ctx, Stage::Hull),
        121 => set_constant_buffers1(ctx, Stage::Domain),
        122 => set_constant_buffers1(ctx, Stage::Geometry),
        123 => set_constant_buffers1(ctx, Stage::Of(1)),
        124 => set_constant_buffers1(ctx, Stage::Of(2)),
        // 125–130: the `*GetConstantBuffers1` mirrors, unanswered like 72–109.
        // 131: SwapDeviceContextState — there are no `ID3DDeviceContextState`
        // objects because `CreateDeviceContextState` has no handler, so a guest
        // never holds one to swap in.
        131 => ctx.finish(E_NOTIMPL),
        // 132: ClearView(this, pView, ColorRGBA[4], pRects, NumRects)
        132 => clear_view(ctx),
        _ => Ok(ctx.finish(E_NOTIMPL)?),
    }
}

/// `ClearView` — the rect-aware clear `ID3D11DeviceContext1` replaces
/// `ClearRenderTargetView`/`ClearUnorderedAccessView*` with.
///
/// The view's kind picks what the `ColorRGBA` argument means, exactly as the
/// three older clear slots do; a depth-stencil view clears to `Depth = 1.0` and
/// `Stencil = 0`, which is what `ClearView`'s color argument leaves implicit.
/// `NumRects == 0` clears the whole view. A partial clear is refused rather than
/// widened: a full clear of a view the guest asked to clear in one rectangle
/// would destroy pixels the guest expects to keep, and the recorded command
/// model has no rectangle.
fn clear_view(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let view = ctx.engine.read_rdx()?;
    let rects = ctx.engine.read_r9()?;
    let count = low(super::argument(ctx, 4)?);
    if view == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    if count != 0 || rects != 0 {
        return ctx.finish(E_NOTIMPL);
    }
    // `pColorRGBA` sits in R8 for `ClearView`, which is the register the three
    // older clear slots read — the color array for a render target, the four
    // words for a UAV — so those two forward unchanged.
    let Some(kind) = ctx.state.d3d11().view(view).map(|record| record.kind) else {
        return ctx.finish(E_INVALIDARG);
    };
    match kind {
        ViewKind::RenderTarget => clear_render_target(ctx),
        ViewKind::UnorderedAccess => clear_unordered_access(ctx),
        ViewKind::DepthStencil => {
            let color = ctx.engine.read_r8()?;
            let depth = f32::from_bits(read_u32(&mut *ctx.engine, color)?);
            record(
                ctx,
                this,
                Command::ClearDepthStencil {
                    view,
                    depth: Some(depth),
                    stencil: Some(0),
                },
            )?;
            ctx.finish(0)
        }
        ViewKind::ShaderResource => ctx.finish(E_INVALIDARG),
    }
}

/// Which binding array a `*Set*` call writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BindKind {
    ConstantBuffer,
    ShaderResource,
    Sampler,
}

/// Which stage's arrays a `*Set*` call writes.
///
/// The geometry stage is its own target: it is not one of the three arrays the
/// draw's pipeline is built from, because a geometry shader runs as a compute
/// kernel of the pre-pass rather than as a stage of that pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// One of the `VS`/`PS`/`CS` arrays.
    Of(usize),
    /// The geometry stage's own arrays.
    Geometry,
    /// The hull stage's own arrays.
    Hull,
    /// The domain stage's own arrays.
    Domain,
}

/// The array a `BindKind` names, for `stage`.
fn binding_array(bindings: &mut Bindings, stage: Stage, kind: BindKind) -> &mut Vec<u64> {
    match (stage, kind) {
        (Stage::Of(stage), BindKind::ConstantBuffer) => &mut bindings.constant_buffers[stage],
        (Stage::Of(stage), BindKind::ShaderResource) => &mut bindings.shader_resources[stage],
        (Stage::Of(stage), BindKind::Sampler) => &mut bindings.samplers[stage],
        (Stage::Geometry, BindKind::ConstantBuffer) => &mut bindings.geometry.constant_buffers,
        (Stage::Geometry, BindKind::ShaderResource) => &mut bindings.geometry.shader_resources,
        (Stage::Geometry, BindKind::Sampler) => &mut bindings.geometry.samplers,
        (Stage::Hull, BindKind::ConstantBuffer) => &mut bindings.hull.constant_buffers,
        (Stage::Hull, BindKind::ShaderResource) => &mut bindings.hull.shader_resources,
        (Stage::Hull, BindKind::Sampler) => &mut bindings.hull.samplers,
        (Stage::Domain, BindKind::ConstantBuffer) => &mut bindings.domain.constant_buffers,
        (Stage::Domain, BindKind::ShaderResource) => &mut bindings.domain.shader_resources,
        (Stage::Domain, BindKind::Sampler) => &mut bindings.domain.samplers,
    }
}

/// `*SetConstantBuffers` / `*SetShaderResources` / `*SetSamplers`, which share
/// one argument shape: `(start slot, count, pointer to an object array)`.
fn set_buffers(
    ctx: &mut HandlerContext<'_>,
    stage: Stage,
    kind: BindKind,
) -> Result<WinApiHandlerResult> {
    // The plain form binds each buffer whole, so it clears any offset a
    // `…SetConstantBuffers1` call left in the slots it writes.
    record_constant_offsets(ctx, stage, 0)?;
    set_resources(ctx, stage, kind)
}

/// `*SetConstantBuffers1`: `*SetConstantBuffers` plus a per-buffer start.
fn set_constant_buffers1(
    ctx: &mut HandlerContext<'_>,
    stage: Stage,
) -> Result<WinApiHandlerResult> {
    let first_constants = super::argument(ctx, 4)?;
    record_constant_offsets(ctx, stage, first_constants)?;
    set_resources(ctx, stage, BindKind::ConstantBuffer)
}

/// Store the byte offset of each slot a constant-buffer call writes.
///
/// `first_constants` is the guest's `pFirstConstant` array, or 0 for "start of
/// the buffer", which is also what NULL means to D3D11.
fn record_constant_offsets(
    ctx: &mut HandlerContext<'_>,
    stage: Stage,
    first_constants: u64,
) -> Result<()> {
    let this = ctx.engine.read_rcx()?;
    let start = u32::try_from(ctx.engine.read_rdx()? & 0xffff_ffff).unwrap_or(0);
    let count = u32::try_from(ctx.engine.read_r8()? & 0xffff_ffff).unwrap_or(0);
    let mut offsets = Vec::with_capacity(usize::try_from(count.min(32)).unwrap_or(0));
    for index in 0..count.min(32) {
        let first = if first_constants == 0 {
            0
        } else {
            let address = first_constants.saturating_add(u64::from(index).saturating_mul(4));
            read_u32(&mut *ctx.engine, address).unwrap_or(0)
        };
        // A constant is one 16-byte shader register.
        offsets.push(first.saturating_mul(16));
    }
    let Some(context) = ctx.state.d3d11().context_mut(this) else {
        return Ok(());
    };
    let array = match stage {
        Stage::Of(index) => &mut context.bindings.constant_offsets[index],
        Stage::Geometry => &mut context.bindings.geometry.constant_offsets,
        Stage::Hull => &mut context.bindings.hull.constant_offsets,
        Stage::Domain => &mut context.bindings.domain.constant_offsets,
    };
    let base = usize::try_from(start).unwrap_or(0);
    if array.len() < base {
        array.resize(base, 0);
    }
    for (offset, value) in offsets.into_iter().enumerate() {
        let index = base.saturating_add(offset);
        if let Some(slot) = array.get_mut(index) {
            *slot = value;
        } else {
            array.push(value);
        }
    }
    Ok(())
}

/// The shared body of every `*Set*` call.
fn set_resources(
    ctx: &mut HandlerContext<'_>,
    stage: Stage,
    kind: BindKind,
) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let start = u32::try_from(ctx.engine.read_rdx()? & 0xffff_ffff).unwrap_or(0);
    let count = u32::try_from(ctx.engine.read_r8()? & 0xffff_ffff).unwrap_or(0);
    let objects = ctx.engine.read_r9()?;
    let mut decoded = Vec::with_capacity(usize::try_from(count.min(32)).unwrap_or(0));
    for index in 0..count.min(32) {
        let address = objects.saturating_add(u64::from(index).saturating_mul(8));
        decoded.push(read_u64(&mut *ctx.engine, address).unwrap_or(0));
    }
    let Some(context) = ctx.state.d3d11().context_mut(this) else {
        return ctx.finish(E_INVALIDARG);
    };
    let array = binding_array(&mut context.bindings, stage, kind);
    let base = usize::try_from(start).unwrap_or(0);
    if array.len() < base {
        array.resize(base, 0);
    }
    for (offset, object) in decoded.into_iter().enumerate() {
        let index = base.saturating_add(offset);
        if let Some(slot) = array.get_mut(index) {
            *slot = object;
        } else {
            array.push(object);
        }
    }
    ctx.finish(0)
}

/// `*SetShader(this, pShader)`.
fn set_shader(ctx: &mut HandlerContext<'_>, stage: Stage) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let shader = ctx.engine.read_rdx()?;
    if let Some(context) = ctx.state.d3d11().context_mut(this) {
        let slot = match stage {
            Stage::Of(index) => &mut context.bindings.shaders[index],
            Stage::Geometry => &mut context.bindings.geometry.shader,
            Stage::Hull => &mut context.bindings.hull.shader,
            Stage::Domain => &mut context.bindings.domain.shader,
        };
        *slot = (shader != 0).then_some(shader);
    }
    ctx.finish(0)
}

/// `*SetSamplers`, which is a `*Set*` call with the same argument shape.
fn set_samplers(ctx: &mut HandlerContext<'_>, stage: Stage) -> Result<WinApiHandlerResult> {
    set_resources(ctx, stage, BindKind::Sampler)
}

/// `IASetVertexBuffers`.
fn set_vertex_buffers(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let start = usize::try_from(ctx.engine.read_rdx()? & 0xffff_ffff).unwrap_or(0);
    let count = usize::try_from(ctx.engine.read_r8()? & 0xffff_ffff)
        .unwrap_or(0)
        .min(32);
    let buffers = ctx.engine.read_r9()?;
    let strides = super::argument(ctx, 4)?;
    let offsets = super::argument(ctx, 5)?;
    let mut decoded = Vec::with_capacity(count);
    for index in 0..count {
        let stride_address = strides.saturating_add(u64::try_from(index).unwrap_or(0) * 4);
        let offset_address = offsets.saturating_add(u64::try_from(index).unwrap_or(0) * 4);
        decoded.push((
            read_u64(
                &mut *ctx.engine,
                buffers.saturating_add(u64::try_from(index).unwrap_or(0) * 8),
            )?,
            read_u32(&mut *ctx.engine, stride_address)?,
            read_u32(&mut *ctx.engine, offset_address)?,
        ));
    }
    let Some(context) = ctx.state.d3d11().context_mut(this) else {
        return ctx.finish(E_INVALIDARG);
    };
    if context.bindings.vertex_buffers.len() < start {
        context.bindings.vertex_buffers.resize(start, (0, 0, 0));
    }
    for (index, entry) in decoded.into_iter().enumerate() {
        let slot = start.saturating_add(index);
        if let Some(entry_slot) = context.bindings.vertex_buffers.get_mut(slot) {
            *entry_slot = entry;
        } else {
            context.bindings.vertex_buffers.push(entry);
        }
    }
    ctx.finish(0)
}

/// `OMSetRenderTargets`.
fn set_render_targets(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let count = usize::try_from(ctx.engine.read_rdx()? & 0xffff_ffff)
        .unwrap_or(0)
        .min(8);
    let views = ctx.engine.read_r8()?;
    let depth = ctx.engine.read_r9()?;
    let mut decoded = Vec::with_capacity(count);
    for index in 0..count {
        decoded.push(read_u64(
            &mut *ctx.engine,
            views.saturating_add(u64::try_from(index).unwrap_or(0) * 8),
        )?);
    }
    apply_render_targets(ctx, this, decoded, depth)
}

/// `OMSetRenderTargetsAndUnorderedAccessViews`.
///
/// The UAV half is bound before the render targets because that is the order a
/// guest's own state is read in; the two halves write different arrays.
fn set_render_targets_and_uavs(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let count = usize::try_from(ctx.engine.read_rdx()? & 0xffff_ffff)
        .unwrap_or(0)
        .min(8);
    let views = ctx.engine.read_r8()?;
    let depth = ctx.engine.read_r9()?;
    let uav_start = usize::try_from(super::argument(ctx, 4)? & 0xffff_ffff).unwrap_or(0);
    let uav_count = usize::try_from(super::argument(ctx, 5)? & 0xffff_ffff)
        .unwrap_or(0)
        .min(8);
    let uavs = super::argument(ctx, 6)?;
    let mut decoded = Vec::with_capacity(count);
    for index in 0..count {
        decoded.push(read_u64(
            &mut *ctx.engine,
            views.saturating_add(u64::try_from(index).unwrap_or(0) * 8),
        )?);
    }
    let mut bound = Vec::with_capacity(uav_count);
    for index in 0..uav_count {
        bound.push(read_u64(
            &mut *ctx.engine,
            uavs.saturating_add(u64::try_from(index).unwrap_or(0) * 8),
        )?);
    }
    {
        let Some(context) = ctx.state.d3d11().context_mut(this) else {
            return ctx.finish(E_INVALIDARG);
        };
        if context.bindings.unordered_access.len() < uav_start {
            context.bindings.unordered_access.resize(uav_start, 0);
        }
        for (index, object) in bound.into_iter().enumerate() {
            let slot = uav_start.saturating_add(index);
            if let Some(entry) = context.bindings.unordered_access.get_mut(slot) {
                *entry = object;
            } else {
                context.bindings.unordered_access.push(object);
            }
        }
    }
    apply_render_targets(ctx, this, decoded, depth)
}

/// Write the render-target views and the depth view onto a context.
fn apply_render_targets(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    views: Vec<u64>,
    depth: u64,
) -> Result<WinApiHandlerResult> {
    let Some(context) = ctx.state.d3d11().context_mut(this) else {
        return ctx.finish(E_INVALIDARG);
    };
    context.bindings.render_targets = views;
    context.bindings.depth_stencil = (depth != 0).then_some(depth);
    // D3D11's own default viewport is the whole of the first render target, so a
    // context that has one and has not been given a viewport gets that rather
    // than the empty rectangle Metal would otherwise see.
    if context.bindings.viewports.is_empty()
        && let Some(view) = context.bindings.render_targets.first().copied()
        && let Some(record) = ctx.state.d3d11().view(view).copied()
        && let Some(resource) = ctx.state.d3d11().resource(record.resource)
    {
        let width = resource.width.max(1);
        let height = resource.height.max(1);
        if let Some(context) = ctx.state.d3d11().context_mut(this) {
            context.bindings.viewports = vec![Viewport::new(width, height)];
        }
    }
    ctx.finish(0)
}

/// `CSSetUnorderedAccessViews`.
fn set_unordered_access(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let start = usize::try_from(ctx.engine.read_rdx()? & 0xffff_ffff).unwrap_or(0);
    let count = usize::try_from(ctx.engine.read_r8()? & 0xffff_ffff)
        .unwrap_or(0)
        .min(8);
    let views = ctx.engine.read_r9()?;
    let mut decoded = Vec::with_capacity(count);
    for index in 0..count {
        decoded.push(read_u64(
            &mut *ctx.engine,
            views.saturating_add(u64::try_from(index).unwrap_or(0) * 8),
        )?);
    }
    let Some(context) = ctx.state.d3d11().context_mut(this) else {
        return ctx.finish(E_INVALIDARG);
    };
    if context.bindings.unordered_access.len() < start {
        context.bindings.unordered_access.resize(start, 0);
    }
    for (index, object) in decoded.into_iter().enumerate() {
        let slot = start.saturating_add(index);
        if let Some(entry) = context.bindings.unordered_access.get_mut(slot) {
            *entry = object;
        } else {
            context.bindings.unordered_access.push(object);
        }
    }
    ctx.finish(0)
}

/// `RSSetViewports`.
fn set_viewports(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let count = usize::try_from(ctx.engine.read_rdx()? & 0xffff_ffff)
        .unwrap_or(0)
        .min(16);
    let viewports = ctx.engine.read_r8()?;
    let mut decoded = Vec::with_capacity(count);
    for index in 0..count {
        let base = viewports.saturating_add(
            u64::try_from(index)
                .unwrap_or(0)
                .saturating_mul(VIEWPORT_SIZE),
        );
        decoded.push(Viewport {
            x: f32::from_bits(read_u32(&mut *ctx.engine, base + VIEWPORT_TOP_LEFT_X)?),
            y: f32::from_bits(read_u32(&mut *ctx.engine, base + VIEWPORT_TOP_LEFT_Y)?),
            width: f32::from_bits(read_u32(&mut *ctx.engine, base + VIEWPORT_WIDTH)?),
            height: f32::from_bits(read_u32(&mut *ctx.engine, base + VIEWPORT_HEIGHT)?),
            min_depth: f32::from_bits(read_u32(&mut *ctx.engine, base + VIEWPORT_MIN_DEPTH)?),
            max_depth: f32::from_bits(read_u32(&mut *ctx.engine, base + VIEWPORT_MAX_DEPTH)?),
        });
    }
    if let Some(context) = ctx.state.d3d11().context_mut(this) {
        context.bindings.viewports = decoded;
    }
    ctx.finish(0)
}

/// `RSSetScissorRects`.
fn set_scissor_rects(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let count = usize::try_from(ctx.engine.read_rdx()? & 0xffff_ffff).unwrap_or(0);
    let rects = ctx.engine.read_r8()?;
    let scissor = if count == 0 || rects == 0 {
        None
    } else {
        let base = rects;
        let left = read_i32(&mut *ctx.engine, base)?;
        let top = read_i32(&mut *ctx.engine, base + 4)?;
        let right = read_i32(&mut *ctx.engine, base + 8)?;
        let bottom = read_i32(&mut *ctx.engine, base + 12)?;
        let _ = RECT_SIZE;
        Some(Scissor {
            left,
            top,
            right,
            bottom,
        })
    };
    if let Some(context) = ctx.state.d3d11().context_mut(this) {
        context.bindings.scissor = scissor;
    }
    ctx.finish(0)
}

/// `i32` at a guest address.
fn read_i32(engine: &mut dyn wie_cpu::CpuEngine, address: u64) -> Result<i32> {
    crate::guest_memory::read_i32(engine, address)
}

/// `f32` passed in an XMM register.
///
/// Win64 hands floating-point arguments the XMM register matching their
/// position (`XMM0..XMM3`), so a call's fourth argument, when it is a `float`,
/// is in `XMM3` — the same convention `crate::xaudio2` reads its float
/// arguments with.
fn read_xmm_f32(engine: &mut dyn wie_cpu::CpuEngine, slot: usize) -> f32 {
    let raw = engine
        .snapshot_thread_context()
        .xmm
        .get(slot)
        .copied()
        .unwrap_or(0);
    f32::from_bits(u32::try_from(raw & u128::from(u32::MAX)).unwrap_or(0))
}

/// `Draw`, `DrawIndexed`, and their instanced forms.
fn draw(
    ctx: &mut HandlerContext<'_>,
    indexed: bool,
    instanced: bool,
) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    // DrawIndexed(IndexCount, StartIndexLocation, BaseVertexLocation)
    // DrawIndexedInstanced(IndexCountPerInstance, InstanceCount,
    //                      StartIndexLocation, BaseVertexLocation)
    // Draw(VertexCount, StartVertexLocation)
    // DrawInstanced(VertexCountPerInstance, InstanceCount,
    //               StartVertexLocation, StartInstanceLocation)
    let (first, second, third, fourth) = (
        ctx.engine.read_rdx()?,
        ctx.engine.read_r8()?,
        ctx.engine.read_r9()?,
        super::argument(ctx, 4)?,
    );
    let args = if instanced {
        DrawArgs {
            vertex_count: low(first),
            instance_count: low(second),
            vertex_start: if indexed { low(fourth) } else { low(third) },
            start_index: if indexed { low(third) } else { 0 },
            first_instance: if indexed {
                low(super::argument(ctx, 5)?)
            } else {
                low(fourth)
            },
            index_count: low(first),
            indexed,
        }
    } else {
        DrawArgs {
            vertex_count: low(first),
            instance_count: 1,
            vertex_start: if indexed { low(third) } else { low(second) },
            start_index: if indexed { low(second) } else { 0 },
            first_instance: 0,
            index_count: low(first),
            indexed,
        }
    };
    if args.vertex_count == 0 || args.instance_count == 0 {
        return ctx.finish(0);
    }
    let bindings = bound(ctx, this);
    let command = Command::Draw {
        bindings: Box::new(bindings),
        args,
    };
    record(ctx, this, command)?;
    ctx.finish(0)
}

/// `Draw*Indirect`.
fn draw_indirect(ctx: &mut HandlerContext<'_>, indexed: bool) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let buffer = ctx.engine.read_rdx()?;
    let offset = u64::from(low(ctx.engine.read_r8()?));
    let bindings = bound(ctx, this);
    let command = Command::DrawIndirect {
        bindings: Box::new(bindings),
        buffer,
        offset,
        indexed,
    };
    record(ctx, this, command)?;
    ctx.finish(0)
}

/// `Dispatch`.
fn dispatch(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let groups = (
        low(ctx.engine.read_rdx()?),
        low(ctx.engine.read_r8()?),
        low(ctx.engine.read_r9()?),
    );
    if groups.0 == 0 || groups.1 == 0 || groups.2 == 0 {
        return ctx.finish(0);
    }
    let bindings = bound(ctx, this);
    let command = Command::Dispatch {
        bindings: Box::new(bindings),
        groups,
    };
    record(ctx, this, command)?;
    ctx.finish(0)
}

/// `DispatchIndirect`.
fn dispatch_indirect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let buffer = ctx.engine.read_rdx()?;
    let offset = u64::from(low(ctx.engine.read_r8()?));
    let bindings = bound(ctx, this);
    let command = Command::DispatchIndirect {
        bindings: Box::new(bindings),
        buffer,
        offset,
    };
    record(ctx, this, command)?;
    ctx.finish(0)
}

/// `ClearRenderTargetView`.
fn clear_render_target(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let view = ctx.engine.read_rdx()?;
    let color = ctx.engine.read_r8()?;
    if view == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let mut rgba = [0.0_f32; 4];
    for (index, slot) in rgba.iter_mut().enumerate() {
        let address = color.saturating_add(u64::try_from(index).unwrap_or(0) * 4);
        *slot = f32::from_bits(read_u32(&mut *ctx.engine, address)?);
    }
    record(ctx, this, Command::ClearRenderTarget { view, color: rgba })?;
    ctx.finish(0)
}

/// `ClearDepthStencilView`.
fn clear_depth_stencil(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let view = ctx.engine.read_rdx()?;
    let flags = low(ctx.engine.read_r8()?);
    // `Depth` is the call's third argument, a `FLOAT`: Win64 puts it in XMM3,
    // the register slot matching its position, not in R9 (which the caller is
    // free to leave holding anything — reading it cleared depth to 0.0, and
    // with the usual `LESS` test every fragment then failed silently).
    let depth = read_xmm_f32(&mut *ctx.engine, 3);
    let stencil = low(super::argument(ctx, 4)?);
    if view == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    // D3D11_CLEAR_DEPTH = 1, D3D11_CLEAR_STENCIL = 2.
    record(
        ctx,
        this,
        Command::ClearDepthStencil {
            view,
            depth: (flags & 1 != 0).then_some(depth),
            stencil: (flags & 2 != 0).then(|| u8::try_from(stencil & 0xFF).unwrap_or(0)),
        },
    )?;
    ctx.finish(0)
}

/// `ClearUnorderedAccessViewUint` / `…Float`.
///
/// A UAV clear is a CPU write of one repeated texel, so it takes the path every
/// other CPU write does. The four values are the texel's channels; only 32-bit
/// channels are modelled, which is what a raw or structured buffer has.
fn clear_unordered_access(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let view = ctx.engine.read_rdx()?;
    let values = ctx.engine.read_r8()?;
    let mut pattern = [0_u8; 16];
    crate::guest_memory::read_bytes(&mut *ctx.engine, values, &mut pattern)?;
    let state = ctx.state.d3d11();
    let Some((view, shape)) = state
        .view(view)
        .copied()
        .and_then(|view| Some((view, shape_of(state.resource(view.resource)?))))
    else {
        return ctx.finish(E_INVALIDARG);
    };
    // A raw or structured view has no format: every word takes the first value.
    let texel = super::state::ResourceRecord::bytes_per_pixel(view.format).unwrap_or(4);
    let texel = usize::try_from(texel).unwrap_or(4).clamp(1, pattern.len());
    let sub = view
        .slice
        .saturating_mul(shape.mip_levels)
        .saturating_add(view.mip);
    let sub = if shape.kind == ResourceKind::Buffer {
        0
    } else {
        sub
    };
    if let Some(region) = shape.region(sub, None) {
        let mut texels = vec![0_u8; shape.region_len(&region)];
        for (byte, value) in texels.iter_mut().zip(pattern.iter().take(texel).cycle()) {
            *byte = *value;
        }
        write_texels(ctx, this, view.resource, region, texels)?;
    }
    ctx.finish(0)
}

/// `GenerateMips`.
fn generate_mips(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    let view = ctx.engine.read_rdx()?;
    if view == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    record(ctx, this, Command::GenerateMips { view })?;
    ctx.finish(0)
}

// ── Command recording ───────────────────────────────────────────────────

/// The bound state a command carries.
fn bound(ctx: &mut HandlerContext<'_>, context: u64) -> Bindings {
    ctx.state
        .d3d11()
        .context(context)
        .map_or_else(Bindings::default, |record| record.bindings.clone())
}

/// Record a command on a context, submitting it when the context is immediate.
pub(super) fn record(ctx: &mut HandlerContext<'_>, context: u64, command: Command) -> Result<()> {
    let deferred = ctx
        .state
        .d3d11()
        .context(context)
        .is_some_and(|record| record.deferred);
    if deferred {
        if let Some(record) = ctx.state.d3d11().context_mut(context) {
            record.recorded.push(command);
        }
        return Ok(());
    }
    submit(ctx, &[command])
}

/// Submit any commands a context still holds (the `Flush` path).
fn submit_pending(ctx: &mut HandlerContext<'_>, context: u64) -> Result<()> {
    let commands = ctx
        .state
        .d3d11()
        .context_mut(context)
        .map(|record| std::mem::take(&mut record.recorded));
    if let Some(commands) = commands {
        submit(ctx, &commands)?;
    }
    Ok(())
}

/// Hand `commands` to the GPU replay.
///
/// The renderer is lifted out of the state table for the call: it needs `&mut`
/// access to its own caches and `&` access to the resource records, which cannot
/// both be borrows of one `D3d11State`.
pub(super) fn submit(ctx: &mut HandlerContext<'_>, commands: &[Command]) -> Result<()> {
    if commands.is_empty() {
        return Ok(());
    }
    let device = crate::gpu::shared_gpu();
    let Some(device) = device else {
        // No Metal on this host: the commands are dropped, which is the headless
        // fall back. Every resource still holds its CPU mirror.
        tracing::debug!(
            target: "wiegui",
            commands = commands.len(),
            "D3D11: no GPU device; commands dropped"
        );
        return Ok(());
    };
    super::dynamic::copy_out_for(ctx, commands)?;
    let state = ctx.state.d3d11();
    let mut renderer = match state.take_renderer() {
        Some(renderer) => renderer,
        None => match super::render::Renderer::new(device) {
            Ok(renderer) => renderer,
            Err(error) => {
                tracing::warn!(target: "wiegui", %error, "D3D11: no GPU renderer");
                return Ok(());
            }
        },
    };
    renderer.evict(&state.take_retired());
    let outcome = renderer.submit(commands, state);
    let written: Vec<u64> = commands
        .iter()
        .flat_map(|command| written_resources(command, state))
        .filter(|resource| renderer.holds(*resource))
        .collect();
    state.restore_renderer(renderer);
    for resource in written {
        if let Some(record) = state.resource_mut(resource) {
            // The mirror no longer describes the texels, so its memory goes too.
            record.gpu_newer = true;
            record.bytes = Vec::new();
        }
    }
    if let Err(error) = outcome {
        // A refused submission is reported once and the frame keeps whatever it
        // had: a wrong picture is worse than a stale one.
        tracing::warn!(target: "wiegui", %error, "D3D11 submission failed");
    }
    Ok(())
}

/// The resources `command` writes on the GPU.
fn written_resources(command: &Command, state: &super::state::D3d11State) -> Vec<u64> {
    let views = match command {
        Command::ClearRenderTarget { view, .. }
        | Command::ClearDepthStencil { view, .. }
        | Command::GenerateMips { view } => vec![*view],
        Command::Draw { bindings, .. } | Command::DrawIndirect { bindings, .. } => bindings
            .render_targets
            .iter()
            .copied()
            .chain(bindings.depth_stencil)
            .collect(),
        Command::Dispatch { bindings, .. } | Command::DispatchIndirect { bindings, .. } => {
            bindings.unordered_access.clone()
        }
        Command::Upload { dest, .. }
        | Command::CopyTexture { dest, .. }
        | Command::ResolveSubresource { dest, .. } => return vec![*dest],
    };
    views
        .into_iter()
        .filter_map(|view| state.view(view).map(|record| record.resource))
        .collect()
}

/// Bring `resource`'s CPU mirror up to date with what the GPU wrote, waiting for
/// the GPU to finish. A resource whose mirror is current costs nothing.
pub(super) fn sync_mirror(ctx: &mut HandlerContext<'_>, resource: u64) {
    if let Err(error) = super::dynamic::copy_out(ctx, resource, None) {
        tracing::warn!(target: "wiegui", %error, resource, "D3D11 mapped block unreadable");
    }
    let state = ctx.state.d3d11();
    if !state
        .resource(resource)
        .is_some_and(|record| record.gpu_newer)
    {
        return;
    }
    let Some(renderer) = state.take_renderer() else {
        return;
    };
    let bytes = state
        .resource(resource)
        .map(|record| renderer.read_back(resource, record));
    state.restore_renderer(renderer);
    let Some(record) = state.resource_mut(resource) else {
        return;
    };
    match bytes {
        Some(Ok(bytes)) => record.bytes = bytes,
        Some(Err(error)) => {
            tracing::warn!(target: "wiegui", %error, resource, "D3D11 readback failed");
        }
        None => {}
    }
    record.ensure_mirror();
    record.gpu_newer = false;
}

/// `ID3D11CommandList` (10 slots).
pub(crate) fn dispatch_command_list(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    if let Some(result) = dispatch_child_slots(ctx, slot, IFACE_COMMAND_LIST)? {
        return Ok(result);
    }
    match slot {
        // 7: GetContextFlags
        7 => ctx.finish(0),
        _ => Ok(ctx.finish(E_NOTIMPL)?),
    }
}

/// `u32` from a Win64 argument's low half.
pub(super) fn low(value: u64) -> u32 {
    u32::try_from(value & 0xffff_ffff).unwrap_or(0)
}
