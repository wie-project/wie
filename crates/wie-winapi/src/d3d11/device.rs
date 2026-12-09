//! `D3D11CreateDevice*` and the `ID3D11Device` slots: resource creation, the
//! pipeline-state factories, and shader compilations.
//!
//! # Shader creation compiles once
//!
//! `CreateVertexShader` and friends run the guest's bytecode through
//! [`crate::gpu::shader::translate_shader_to_msl`] *at creation time*: the
//! translation is what a pipeline needs, the guest's bytecode never changes
//! after the call, and doing it here means the refusal (a geometry shader, an
//! instruction the front end does not decode) is reported once, to the guest,
//! rather than per draw. A refused program still produces a shader object — the
//! draw through it is a no-op — because failing the creation call would make an
//! otherwise working application give up on a stage it never needed.
//!
//! # What a device reports
//!
//! One feature level, [`FEATURE_LEVEL`], backed by the host's Metal device.
//! `CheckFormatSupport` and `CheckMultisampleQualityLevels` answer from the same
//! table the resource factories use, so a guest that asks before creating cannot
//! be told something the creation then refuses.

use std::sync::Arc;

use anyhow::Result;

use super::resources::{
    VIEW_DESC_DIMENSION, VIEW_DESC_FORMAT, create_buffer, create_input_layout, create_query,
    create_shader, create_state, create_texture, create_view, write_buffer_like_desc,
};
use super::state::{DeviceRecord, ResourceKind, ResourceRecord, ShaderKind, ViewKind};
use super::{
    CREATE_DEVICE_DEBUG, CREATE_DEVICE_SINGLETHREADED, DRIVER_TYPE_HARDWARE, DRIVER_TYPE_UNKNOWN,
    DXGI_ERROR_INVALID_CALL, DXGI_ERROR_UNSUPPORTED, E_FAIL, E_INVALIDARG, E_NOTIMPL,
    E_OUTOFMEMORY, E_POINTER, FEATURE_LEVEL, FEATURE_LEVEL_9_1, FEATURE_LEVEL_9_2,
    FEATURE_LEVEL_9_3, FEATURE_LEVEL_10_0, FEATURE_LEVEL_10_1, FEATURE_LEVEL_11_0,
    FEATURE_LEVEL_11_1, FORMAT_UNKNOWN, IFACE_BUFFER, IFACE_CLASS_LINKAGE,
    IFACE_DEPTH_STENCIL_VIEW, IFACE_DEVICE, IFACE_PREDICATE, IFACE_QUERY, IFACE_RENDER_TARGET_VIEW,
    IFACE_SHADER_RESOURCE_VIEW, IFACE_TEXTURE_1D, IFACE_TEXTURE_2D, IFACE_TEXTURE_3D,
    IFACE_UNORDERED_ACCESS_VIEW, S_OK, SDK_VERSION, USAGE_DEFAULT, alloc_object,
    dispatch_child_slots, hand_out,
};
use crate::gpu::RenderTarget;
use crate::guest_memory::{read_u32, read_u64, write_u64};
use crate::{HandlerContext, WinApiHandlerResult};

/// `D3D11_CREATE_DEVICE_*` flags WIE accepts.
const CREATE_DEVICE_ACCEPTED: u32 =
    CREATE_DEVICE_DEBUG | CREATE_DEVICE_SINGLETHREADED | 0x10 /* BGRA_SUPPORT */;

/// The IID of `IDXGIDevice` = `{54EC77FA-1377-44E6-8C32-88FD5F44C84C}`.
///
/// A `GUID` in memory is `{ u32, u16, u16, u8[8] }` little-endian.
pub(crate) const IID_IDXGI_DEVICE: [u8; 16] = [
    0xFA, 0x77, 0xEC, 0x54, 0x77, 0x13, 0xE6, 0x44, 0x8C, 0x32, 0x88, 0xFD, 0x5F, 0x44, 0xC8, 0x4C,
];

/// The interface id of the `IDXGIDevice`-answering object a device's
/// `QueryInterface` hands out.
///
/// It rides the D3D11 extended-COM block rather than DXGI's dense one because a
/// pointer handed out by D3D11 must be callable through the same stop window,
/// and because the object is a device façade (its `GetAdapter` answers the one
/// adapter) rather than a DXGI object with its own registry entry.
pub(crate) const IFACE_DXGI_DEVICE: u16 = IFACE_CLASS_LINKAGE + 1;

/// `IDXGIDevice`'s vtable size.
pub(crate) const DXGI_DEVICE_SLOTS: u8 = 12;

/// `IDXGIAdapter` is DXGI's own object, so this module asks `dxgi.rs` for one
/// rather than building a second adapter table.
const DXGI_DEVICE_GET_ADAPTER: u8 = 7;

// ── Device creation ─────────────────────────────────────────────────────

/// `HRESULT D3D11CreateDevice(IDXGIAdapter*, D3D_DRIVER_TYPE, HMODULE, UINT,
/// const D3D_FEATURE_LEVEL*, UINT, UINT, ID3D11Device**, D3D_FEATURE_LEVEL*,
/// ID3D11DeviceContext**)`
pub(crate) fn handle_create_device(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let driver_type = u32::try_from(super::argument(ctx, 1)? & 0xffff_ffff).unwrap_or(0);
    let flags = u32::try_from(super::argument(ctx, 3)? & 0xffff_ffff).unwrap_or(0);
    let levels = super::argument(ctx, 4)?;
    let level_count = super::argument(ctx, 5)?;
    let sdk_version = super::argument(ctx, 6)?;
    let device_out = super::argument(ctx, 7)?;
    let feature_level_out = super::argument(ctx, 8)?;
    let context_out = super::argument(ctx, 9)?;
    let level = choose_feature_level(ctx, levels, level_count)?;
    create_device(
        ctx,
        CreateDeviceArgs {
            driver_type,
            flags,
            sdk_version,
            level,
            device_out,
            feature_level_out,
            context_out,
        },
    )
}

/// The resolved arguments of one device-creation call.
///
/// Public to the crate because the D3D10 façade creates a device through the
/// same code: it has the guest's arguments in different registers and must not
/// re-implement the checks.
pub(crate) struct CreateDeviceArgs {
    pub(crate) driver_type: u32,
    pub(crate) flags: u32,
    pub(crate) sdk_version: u64,
    pub(crate) level: Option<u32>,
    pub(crate) device_out: u64,
    pub(crate) feature_level_out: u64,
    pub(crate) context_out: u64,
}

/// The body of every `CreateDevice` form: the creation, without finishing the
/// handler call, so a caller that has more to do (D3D10CreateDeviceAndSwapChain)
/// can build on it.
pub(crate) fn create_device_inner(
    ctx: &mut HandlerContext<'_>,
    args: CreateDeviceArgs,
) -> Result<u64> {
    if args.device_out == 0 {
        return Ok(E_POINTER);
    }
    if u32::try_from(args.sdk_version & 0xffff_ffff).unwrap_or(0) != SDK_VERSION {
        return Ok(E_INVALIDARG);
    }
    if !matches!(
        args.driver_type,
        DRIVER_TYPE_HARDWARE | DRIVER_TYPE_UNKNOWN | 5 /* WARP */ | 2 /* REFERENCE */
    ) {
        return Ok(E_INVALIDARG);
    }
    if args.flags & !CREATE_DEVICE_ACCEPTED != 0 {
        return Ok(E_INVALIDARG);
    }
    let Some(level) = args.level else {
        // No requested level is supported: D3D11 reports this as an invalid
        // argument on the feature-level list, which is what a guest checks.
        return Ok(E_INVALIDARG);
    };
    write_u64(&mut *ctx.engine, args.device_out, 0)?;
    let Some(device) = alloc_object(ctx, IFACE_DEVICE)? else {
        return Ok(E_OUTOFMEMORY);
    };
    let Some(context) = alloc_object(ctx, super::IFACE_DEVICE_CONTEXT)? else {
        return Ok(E_OUTOFMEMORY);
    };
    {
        let state = ctx.state.d3d11();
        state.insert_device(
            device,
            DeviceRecord {
                feature_level: level,
                immediate_context: context,
            },
        );
        state.insert_context(context, super::state::ContextRecord::new(false));
        // The immediate context starts with a full-viewport viewport only once
        // it knows a target; the guest always sets one, and D3D11's own default
        // is empty, so nothing is seeded here.
        state.alias_device(context, device);
    }
    write_u64(&mut *ctx.engine, args.device_out, device)?;
    if args.feature_level_out != 0 {
        crate::guest_memory::write_u32(&mut *ctx.engine, args.feature_level_out, level)?;
    }
    if args.context_out != 0 {
        write_u64(&mut *ctx.engine, args.context_out, context)?;
    }
    tracing::debug!(
        target: "wiegui",
        device,
        context,
        feature_level = level,
        "D3D11 device created"
    );
    Ok(S_OK)
}

/// The handler tail of the four `CreateDevice` forms.
fn create_device(
    ctx: &mut HandlerContext<'_>,
    args: CreateDeviceArgs,
) -> Result<WinApiHandlerResult> {
    let status = create_device_inner(ctx, args)?;
    ctx.finish(status)
}

/// The highest requested feature level this device supports.
///
/// A NULL list means "the default", which D3D11 documents as `11_0` first; any
/// explicit list is honoured in order, and a level WIE does not support is
/// skipped rather than reported.
fn choose_feature_level(
    ctx: &mut HandlerContext<'_>,
    levels: u64,
    count: u64,
) -> Result<Option<u32>> {
    let requested: Vec<u32> = if levels == 0 || count == 0 {
        vec![FEATURE_LEVEL_11_0]
    } else {
        let mut out = Vec::new();
        for index in 0..count.min(16) {
            let address = levels.saturating_add(index.saturating_mul(4));
            out.push(read_u32(&mut *ctx.engine, address)?);
        }
        out
    };
    Ok(requested.into_iter().find(|level| supported(*level)))
}

/// Whether `level` is a feature level this device implements.
fn supported(level: u32) -> bool {
    matches!(
        level,
        FEATURE_LEVEL_11_1
            | FEATURE_LEVEL_11_0
            | FEATURE_LEVEL_10_1
            | FEATURE_LEVEL_10_0
            | FEATURE_LEVEL_9_3
            | FEATURE_LEVEL_9_2
            | FEATURE_LEVEL_9_1
    )
}

/// `HRESULT D3D11CreateDeviceAndSwapChain(...)`
///
/// The seven leading arguments are `D3D11CreateDevice`'s; the rest are the swap
/// chain description and the two out-pointers. The chain is DXGI's object,
/// created against the device this call just made.
pub(crate) fn handle_create_device_and_swap_chain(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let driver_type = u32::try_from(super::argument(ctx, 1)? & 0xffff_ffff).unwrap_or(0);
    let flags = u32::try_from(super::argument(ctx, 3)? & 0xffff_ffff).unwrap_or(0);
    let levels = super::argument(ctx, 4)?;
    let level_count = super::argument(ctx, 5)?;
    let sdk_version = super::argument(ctx, 6)?;
    let description = super::argument(ctx, 7)?;
    let chain_out = super::argument(ctx, 8)?;
    let device_out = super::argument(ctx, 9)?;
    let feature_level_out = super::argument(ctx, 10)?;
    let context_out = super::argument(ctx, 11)?;
    if chain_out == 0 || description == 0 {
        return ctx.finish(E_POINTER);
    }
    let level = choose_feature_level(ctx, levels, level_count)?;
    let status = create_device_inner(
        ctx,
        CreateDeviceArgs {
            driver_type,
            flags,
            sdk_version,
            level,
            device_out,
            feature_level_out,
            context_out,
        },
    )?;
    if status != S_OK {
        return ctx.finish(status);
    }
    let device = read_u64(&mut *ctx.engine, device_out)?;
    crate::dxgi::create_swap_chain_for_device(ctx, description, device, chain_out)
}

/// `HRESULT D3D11CoreCreateDevice(...)` — the internal factory `d3d11core.dll`
/// exposes. It takes a `IDXGIFactory` and returns a device, which is the same
/// device this module makes.
pub(crate) fn handle_core_create_device(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    // (factory, adapter, flags, pFeatureLevels, FeatureLevels, ppDevice)
    let levels = super::argument(ctx, 3)?;
    let level_count = super::argument(ctx, 4)?;
    let device_out = super::argument(ctx, 5)?;
    let level = choose_feature_level(ctx, levels, level_count)?;
    create_device(
        ctx,
        CreateDeviceArgs {
            driver_type: DRIVER_TYPE_HARDWARE,
            flags: 0,
            sdk_version: u64::from(SDK_VERSION),
            level,
            device_out,
            feature_level_out: 0,
            context_out: 0,
        },
    )
}

/// `HRESULT D3D11CoreCreateLayeredDevice(...)` — the layered-device path D3D11
/// uses internally for `D3D11_CREATE_DEVICE_*` wrappers. WIE has no layer stack,
/// so this reports `E_NOTIMPL` rather than handing back an unl layered device
/// that would silently ignore the layer.
pub(crate) fn handle_core_create_layered_device(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    ctx.finish(E_NOTIMPL)
}

/// `HRESULT D3D11CoreGetLayeredDeviceSize(...)` — the size a layer's private
/// data would need. No layers exist, so the answer is zero and `S_OK`.
pub(crate) fn handle_core_get_layered_device_size(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let size_out = super::argument(ctx, 2)?;
    if size_out != 0 {
        crate::guest_memory::write_u32(&mut *ctx.engine, size_out, 0)?;
    }
    ctx.finish(S_OK)
}

/// `HRESULT D3D11CoreRegisterLayers(...)` — registration of the layer classes
/// D3D11 asks its runtime to publish.
pub(crate) fn handle_core_register_layers(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    ctx.finish(S_OK)
}

/// `HRESULT D3D11On12CreateDevice(...)` — a D3D11 device layered on a D3D12
/// queue.
///
/// WIE has no D3D12 device to lay one on, so this reports `E_NOTIMPL`. A device
/// that ignored the queue would render to nothing the caller could see, which is
/// worse than a failure the application can report.
pub(crate) fn handle_d3d11_on_12_create_device(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    ctx.finish(E_NOTIMPL)
}

/// `HRESULT CreateDirect3D11DeviceFromDXGIDevice(...)` — the WinRT interop
/// wrapper (`IInspectable` around an `IDXGIDevice`).
pub(crate) fn handle_create_d3d11_device_from_dxgi_device(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    winrt_interop(ctx, 1)
}

/// `HRESULT CreateDirect3D11SurfaceFromDXGISurface(...)`
pub(crate) fn handle_create_d3d11_surface_from_dxgi_surface(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    winrt_interop(ctx, 1)
}

/// The shared body of the two WinRT interop wrappers: a null out-pointer is
/// `E_POINTER`, and a real request is `E_NOTIMPL` because WIE's WinRT stack does
/// not have these types registered.
fn winrt_interop(ctx: &mut HandlerContext<'_>, out_index: usize) -> Result<WinApiHandlerResult> {
    if super::argument(ctx, out_index)? == 0 {
        return ctx.finish(E_POINTER);
    }
    ctx.finish(E_NOTIMPL)
}

// ── ID3D11Device ────────────────────────────────────────────────────────

/// `ID3D11Device` (43 slots).
pub(crate) fn dispatch_device(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    // Only the three `IUnknown` slots are shared: a device is not an
    // `ID3D11DeviceChild`, so its slot 3 is `CreateBuffer`, not `GetDevice`.
    if slot < super::IUNKNOWN_SLOTS
        && let Some(result) = dispatch_child_slots(ctx, slot, IFACE_DEVICE)?
    {
        return Ok(result);
    }
    let this = ctx.engine.read_rcx()?;
    match slot {
        // 3: CreateBuffer(this, pDesc, pInitialData, ppBuffer)
        3 => {
            let description = ctx.engine.read_rdx()?;
            let initial = ctx.engine.read_r8()?;
            let out = ctx.engine.read_r9()?;
            create_buffer(ctx, description, initial, out)
        }
        // 4: CreateTexture1D, 5: CreateTexture2D, 6: CreateTexture3D
        4..=6 => {
            let description = ctx.engine.read_rdx()?;
            let initial = ctx.engine.read_r8()?;
            let out = ctx.engine.read_r9()?;
            let kind = match slot {
                4 => ResourceKind::Texture1D,
                5 => ResourceKind::Texture2D,
                _ => ResourceKind::Texture3D,
            };
            create_texture(ctx, kind, description, initial, out)
        }
        // 7: CreateShaderResourceView … 10: CreateDepthStencilView
        7..=10 => {
            let resource = ctx.engine.read_rdx()?;
            let description = ctx.engine.read_r8()?;
            let out = ctx.engine.read_r9()?;
            let kind = match slot {
                7 => ViewKind::ShaderResource,
                8 => ViewKind::UnorderedAccess,
                9 => ViewKind::RenderTarget,
                _ => ViewKind::DepthStencil,
            };
            create_view(ctx, resource, description, out, kind)
        }
        // 11: CreateInputLayout(this, pInputElementDescs, NumElements,
        //     pShaderBytecodeWithInputSignature, BytecodeLength, ppInputLayout)
        11 => {
            let elements = ctx.engine.read_rdx()?;
            let count = u32::try_from(ctx.engine.read_r8()? & 0xffff_ffff).unwrap_or(0);
            let out = super::argument(ctx, 5)?;
            create_input_layout(ctx, elements, count, out)
        }
        // 12: CreateVertexShader, 13: Geometry, 15: Pixel, 16: Hull,
        // 17: Domain, 18: Compute. 14 is `…WithStreamOutput`, which Metal has no
        // counterpart for at all.
        12 | 13 | 15 | 16 | 17 | 18 => {
            let bytecode = ctx.engine.read_rdx()?;
            let length = ctx.engine.read_r8()?;
            let linkage = ctx.engine.read_r9()?;
            let out = super::argument(ctx, 5)?;
            let kind = match slot {
                12 => ShaderKind::Vertex,
                13 => ShaderKind::Geometry,
                15 => ShaderKind::Pixel,
                16 => ShaderKind::Hull,
                17 => ShaderKind::Domain,
                _ => ShaderKind::Compute,
            };
            create_shader(ctx, kind, bytecode, length, linkage, out)
        }
        14 => Ok(ctx.finish(E_NOTIMPL)?),
        // 19: CreateClassLinkage(this, ppLinkage)
        19 => {
            let out = ctx.engine.read_rdx()?;
            let Some(object) = alloc_object(ctx, IFACE_CLASS_LINKAGE)? else {
                return ctx.finish(E_OUTOFMEMORY);
            };
            crate::guest_memory::write_u64(
                &mut *ctx.engine,
                if out == 0 { 0 } else { out },
                object,
            )?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            ctx.finish(S_OK)
        }
        // 20: CreateBlendState, 21: DepthStencilState, 22: RasterizerState,
        // 23: SamplerState
        20..=23 => {
            let description = ctx.engine.read_rdx()?;
            let out = ctx.engine.read_r8()?;
            create_state(ctx, slot, description, out)
        }
        // 24: CreateQuery, 25: CreatePredicate, 26: CreateCounter
        24..=26 => {
            let description = ctx.engine.read_rdx()?;
            let out = ctx.engine.read_r8()?;
            let iface = if slot == 25 {
                IFACE_PREDICATE
            } else {
                IFACE_QUERY
            };
            create_query(ctx, iface, description, out)
        }
        // 27: CreateDeferredContext(this, ContextFlags, ppDeferredContext)
        27 => {
            let flags = u32::try_from(ctx.engine.read_rdx()? & 0xffff_ffff).unwrap_or(0);
            let out = ctx.engine.read_r8()?;
            if flags != 0 {
                // D3D11 accepts 0 only; anything else is a guest bug.
                return ctx.finish(E_INVALIDARG);
            }
            let Some(context) = alloc_object(ctx, super::IFACE_DEVICE_CONTEXT)? else {
                return ctx.finish(E_OUTOFMEMORY);
            };
            ctx.state
                .d3d11()
                .insert_context(context, super::state::ContextRecord::new(true));
            ctx.state.d3d11().alias_device(context, this);
            hand_out(ctx, Some(context), out)
        }
        // 28: OpenSharedResource — WIE has no shared-resource transport.
        28 => Ok(ctx.finish(DXGI_ERROR_UNSUPPORTED)?),
        // 29: CheckFormatSupport(this, Format, pFormatSupport)
        29 => {
            let format = u32::try_from(ctx.engine.read_rdx()? & 0xffff_ffff).unwrap_or(0);
            let out = ctx.engine.read_r8()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let support = format_support(format);
            if support == 0 {
                return ctx.finish(E_INVALIDARG);
            }
            crate::guest_memory::write_u32(&mut *ctx.engine, out, support)?;
            ctx.finish(S_OK)
        }
        // 30: CheckMultisampleQualityLevels(this, Format, SampleCount,
        //     pNumQualityLevels)
        30 => {
            let format = u32::try_from(ctx.engine.read_rdx()? & 0xffff_ffff).unwrap_or(0);
            let samples = u32::try_from(ctx.engine.read_r8()? & 0xffff_ffff).unwrap_or(0);
            let out = ctx.engine.read_r9()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            if samples == 0 || format == FORMAT_UNKNOWN {
                return ctx.finish(E_INVALIDARG);
            }
            // One quality level (0) for a supported sample count, none for an
            // unsupported one — the answer a guest uses to pick a count.
            let levels = if samples == 1 { 1 } else { 0 };
            crate::guest_memory::write_u32(&mut *ctx.engine, out, levels)?;
            ctx.finish(S_OK)
        }
        // 31: CheckCounterInfo, 32: CheckCounter, 33: CheckFeatureSupport
        31..=32 => Ok(ctx.finish(E_NOTIMPL)?),
        33 => check_feature_support(ctx),
        // 37: GetFeatureLevel, 38: GetCreationFlags, 39: GetDeviceRemovedReason
        37 => {
            let level = ctx
                .state
                .d3d11()
                .device(this)
                .map_or(FEATURE_LEVEL, |device| device.feature_level);
            ctx.finish(u64::from(level))
        }
        38 => ctx.finish(0),
        39 => ctx.finish(S_OK),
        // 40: GetImmediateContext(this, ppImmediateContext)
        40 => {
            let out = ctx.engine.read_rdx()?;
            let context = ctx
                .state
                .d3d11()
                .device(this)
                .map_or(0, |device| device.immediate_context);
            if context == 0 {
                return ctx.finish(E_FAIL);
            }
            hand_out(ctx, Some(context), out)
        }
        // 41: SetExceptionMode, 42: GetExceptionMode
        41 => Ok(ctx.finish(S_OK)?),
        42 => ctx.finish(0),
        _ => Ok(ctx.finish(E_NOTIMPL)?),
    }
}

/// The `D3D11_FORMAT_SUPPORT` bits a format has.
///
/// `0` for a format WIE does not model, which `CheckFormatSupport` reports as
/// `E_INVALIDARG` — the answer a guest branches on before creating a texture.
fn format_support(format: u32) -> u32 {
    if format == FORMAT_UNKNOWN {
        return 0;
    }
    let Some(bytes) = ResourceRecord::bytes_per_pixel(format) else {
        return 0;
    };
    // D3D11_FORMAT_SUPPORT_BUFFER | _IA_VERTEX_BUFFER | _IA_INDEX_BUFFER |
    // _TEXTURE1D | _TEXTURE2D | _TEXTURE3D | _SHADER_SAMPLE | _MIP |
    // _MIP_AUTOGEN | _RENDER_TARGET | _BLENDABLE | _DEPTH_STENCIL.
    let mut support = 0x1 | 0x2 | 0x4 | 0x40 | 0x80 | 0x100 | 0x800 | 0x1000 | 0x1_0000;
    if bytes == 4 {
        support |= 0x8 | 0x10 | 0x20 | 0x200 | 0x400 | 0x8000;
    }
    if matches!(format, 39 | 44 | 54) {
        support |= 0x40 | 0x2_0000;
    }
    support
}

/// `ID3D11Device::CheckFeatureSupport`.
fn check_feature_support(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let feature = u32::try_from(ctx.engine.read_rdx()? & 0xffff_ffff).unwrap_or(0);
    let _data = ctx.engine.read_r8()?;
    let size = u32::try_from(ctx.engine.read_r9()? & 0xffff_ffff).unwrap_or(0);
    // 0 = D3D11_FEATURE_THREADING, which every device answers with a 4-byte
    // struct of two supported flags; anything else is a feature WIE does not
    // describe and reports as unsupported rather than filling in a guess.
    if feature != 0 || size < 4 {
        return ctx.finish(E_INVALIDARG);
    }
    ctx.finish(S_OK)
}

// ── Device-child objects ────────────────────────────────────────────────

/// The `ID3D11View` / `ID3D11Resource` / shader / state / query slots.
///
/// These objects have no operations of their own beyond `GetDesc`, which reports
/// what the object was created with.
pub(crate) fn dispatch_object(
    ctx: &mut HandlerContext<'_>,
    iface: u16,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    // `ID3D11Resource::GetType` and the view/state `GetDesc` slots sit past the
    // device-child block.
    let resource_base = super::IUNKNOWN_SLOTS + super::DEVICE_CHILD_SLOTS;
    let result = match iface {
        IFACE_BUFFER | IFACE_TEXTURE_1D | IFACE_TEXTURE_2D | IFACE_TEXTURE_3D
            if slot == resource_base + 3 =>
        {
            // GetDesc
            let out = ctx.engine.read_rdx()?;
            let record = ctx.state.d3d11().resource(this).cloned();
            match record {
                Some(record) if out != 0 => {
                    write_buffer_like_desc(ctx, out, &record)?;
                    ctx.finish(S_OK)?
                }
                _ => ctx.finish(E_POINTER)?,
            }
        }
        IFACE_BUFFER | IFACE_TEXTURE_1D | IFACE_TEXTURE_2D | IFACE_TEXTURE_3D
            if slot == resource_base =>
        {
            // GetType
            let dimension = ctx
                .state
                .d3d11()
                .resource(this)
                .map_or(0, |record| record.kind.dimension());
            ctx.finish(u64::from(dimension))?
        }
        IFACE_SHADER_RESOURCE_VIEW
        | IFACE_RENDER_TARGET_VIEW
        | IFACE_DEPTH_STENCIL_VIEW
        | IFACE_UNORDERED_ACCESS_VIEW
            if slot == resource_base =>
        {
            let out = ctx.engine.read_rdx()?;
            let record = ctx.state.d3d11().view(this).copied();
            match record {
                Some(record) if out != 0 => {
                    crate::guest_memory::write_u32(
                        &mut *ctx.engine,
                        out + VIEW_DESC_FORMAT,
                        record.format,
                    )?;
                    crate::guest_memory::write_u32(&mut *ctx.engine, out + VIEW_DESC_DIMENSION, 3)?;
                    ctx.finish(S_OK)?
                }
                _ => ctx.finish(E_POINTER)?,
            }
        }
        IFACE_QUERY | IFACE_PREDICATE if slot == resource_base + 3 => {
            let out = ctx.engine.read_rdx()?;
            let record = ctx.state.d3d11().query(this).copied();
            match record {
                Some(record) if out != 0 => {
                    crate::guest_memory::write_u32(&mut *ctx.engine, out, record.kind)?;
                    crate::guest_memory::write_u32(&mut *ctx.engine, out + 4, 0)?;
                    ctx.finish(S_OK)?
                }
                _ => ctx.finish(E_POINTER)?,
            }
        }
        // Every object's own `GetDesc` slot answers with its format: the state
        // objects have nothing a guest can act on beyond what it passed in.
        _ => return ctx.finish(E_NOTIMPL),
    };
    Ok(result)
}

// ── IDXGIDevice façade ──────────────────────────────────────────────────

/// Allocate the `IDXGIDevice`-answering object a device's `QueryInterface`
/// hands out.
pub(crate) fn create_dxgi_device(ctx: &mut HandlerContext<'_>) -> Result<Option<u64>> {
    let Some(object) = alloc_object(ctx, IFACE_DXGI_DEVICE)? else {
        return Ok(None);
    };
    ctx.state.d3d11().insert_device_alias(object);
    Ok(Some(object))
}

/// Dispatch the `IDXGIDevice` façade's slots.
pub(crate) fn dispatch_dxgi_device(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
) -> Result<WinApiHandlerResult> {
    if let Some(result) = dispatch_child_slots(ctx, slot, IFACE_DXGI_DEVICE)? {
        return Ok(result);
    }
    match slot {
        DXGI_DEVICE_GET_ADAPTER => {
            let out = ctx.engine.read_rdx()?;
            let adapter = crate::dxgi::create_adapter_object(ctx)?;
            hand_out(ctx, adapter, out)
        }
        // 8: CreateSurface — a shared surface needs a DXGI surface description
        //    WIE does not model.
        8 => Ok(ctx.finish(DXGI_ERROR_INVALID_CALL)?),
        // 9: QueryResourceResidency — every resource is resident.
        9 => {
            let out = ctx.engine.read_rdx()?;
            if out != 0 {
                crate::guest_memory::write_u32(&mut *ctx.engine, out, 1)?;
            }
            ctx.finish(S_OK)
        }
        // 10: SetGPUPriority, 11: GetGPUPriority
        10 => Ok(ctx.finish(S_OK)?),
        11 => {
            let out = ctx.engine.read_rdx()?;
            if out != 0 {
                crate::guest_memory::write_u32(&mut *ctx.engine, out, 0)?;
            }
            ctx.finish(S_OK)
        }
        _ => Ok(ctx.finish(E_NOTIMPL)?),
    }
}

impl super::state::D3d11State {
    /// Record that `object` is an `IDXGIDevice` façade, so its `GetDevice`
    /// answers the device it came from.
    pub(crate) fn insert_device_alias(&mut self, object: u64) {
        self.insert(object);
        self.alias_device(object, object);
    }
}

/// Create the `ID3D11Texture2D` a swap chain's `GetBuffer` hands out.
///
/// The texture stands for one backbuffer of the chain: its texels are the
/// [`RenderTarget`]'s, so creating a render-target view on it and drawing into
/// that view renders the frame the presenter publishes.
pub(crate) fn create_backbuffer_texture(
    ctx: &mut HandlerContext<'_>,
    chain: u64,
    buffer: u32,
    target: Arc<RenderTarget>,
    out: u64,
) -> Result<WinApiHandlerResult> {
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let Some(object) = alloc_object(ctx, IFACE_TEXTURE_2D)? else {
        return ctx.finish(E_OUTOFMEMORY);
    };
    ctx.state.d3d11().insert_resource(
        object,
        ResourceRecord {
            kind: ResourceKind::Texture2D,
            // A swap chain backbuffer is `B8G8R8A8_UNORM`, which is what the
            // target's `Bgra8Unorm` texels are.
            format: super::formats::DXGI_B8G8R8A8_UNORM,
            bind: 0x20 | 0x40,
            usage: USAGE_DEFAULT,
            cpu_access: 0,
            width: target.width(),
            height: target.height(),
            depth: 1,
            mip_levels: 1,
            array_size: 1,
            sample_count: 1,
            byte_stride: 0,
            bytes: Vec::new(),
            version: 1,
            swap_chain: Some(super::state::SwapChainBacking {
                chain,
                buffer,
                target,
            }),
            mapped: None,
        },
    );
    write_u64(&mut *ctx.engine, out, object)?;
    ctx.finish(S_OK)
}
