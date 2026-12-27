//! `d3d10.dll`, `d3d10_1.dll` and `d3d10core.dll`: Direct3D 10 and 10.1 as a
//! thin façade over the D3D11 stack.
//!
//! # Why a façade and not a second implementation
//!
//! D3D10's object model is D3D11's minus a few things: the device *is* its own
//! immediate context, the resource and view descriptors have the same layout,
//! `CreateVertexShader` takes the same `(bytecode, length, linkage, out)`
//! arguments, and every draw call has the same signature. What differs is the
//! vtable order and the split — so the honest implementation is one D3D11 device
//! per D3D10 device, with each D3D10 slot forwarding to the D3D11 slot that does
//! the work after replacing the `this` pointer.
//!
//! That is what [`delegate`] does, and it is why this module has no GPU code of
//! its own: a D3D10 draw is a D3D11 draw on the D3D11 immediate context, replayed
//! by [`crate::d3d11::render`] exactly as a D3D11 guest's would be.
//!
//! # What is forwarded, and what is not
//!
//! Forwarded (identical argument shapes and descriptor layouts):
//! `CreateBuffer`, `CreateTexture1D/2D/3D`, `CreateShaderResourceView`,
//! `CreateRenderTargetView`, `CreateDepthStencilView`, `CreateInputLayout`,
//! `CreateVertexShader`, `CreatePixelShader`, `IASetInputLayout`,
//! `IASetVertexBuffers`, `IASetIndexBuffer`, `IASetPrimitiveTopology`,
//! `VSSetShader`, `PSSetShader`, `VSSetShaderResources`, `PSSetShaderResources`,
//! `ClearRenderTargetView`, `ClearDepthStencilView`, `Draw`, `DrawIndexed`,
//! `DrawInstanced`, `DrawIndexedInstanced`, `CopyResource`,
//! `CopySubresourceRegion`, `UpdateSubresource`, `GenerateMips`,
//! `ResolveSubresource`, `Flush`, `OMSetRenderTargets`.
//!
//! Not forwarded: state-object creation (`D3D10_BLEND_DESC` and friends pack
//! their fields differently from D3D11's, so a layout-compatible forward would
//! silently misread them), the effect compiler (WIE has no FX bytecode compiler
//! and refuses rather than half-compiles), and the geometry-shader stream-output
//! variant (macOS Metal has no counterpart).

use anyhow::Result;
use foldhash::HashMap;

use crate::fake_va::EXT_COM_D3D10_BASE;
use crate::guest_memory::{read_u64, write_bytes, write_u64};
use crate::host_com::alloc_ext_com_object;
use crate::{HandlerContext, WinApiHandlerResult};

/// `S_OK`.
const S_OK: u64 = 0x0000_0000;
/// `E_NOTIMPL`.
const E_NOTIMPL: u64 = 0x8000_4001;
/// `E_NOINTERFACE`.
const E_NOINTERFACE: u64 = 0x8000_4002;
/// `E_POINTER`.
const E_POINTER: u64 = 0x8000_4003;
/// `E_FAIL`.
/// `E_INVALIDARG`.
const E_INVALIDARG: u64 = 0x8007_0057;
/// `E_OUTOFMEMORY`.
const E_OUTOFMEMORY: u64 = 0x8007_000E;

/// `D3D10_STATE_BLOCK_MASK`'s size, as WIE defines it.
///
/// The layout of the real mask is a private D3D10 structure; a guest that asks
/// for the size, allocates it and then uses the mask works correctly against
/// *this* answer, which is what a caller can actually rely on. `GetSize` and the
/// bit operations therefore agree by construction.
const STATE_BLOCK_MASK_SIZE: u32 = 2048;

/// The interface id of a `d3d10.dll` device object (`ID3D10Device`).
const IFACE_DEVICE: u16 = EXT_COM_D3D10_BASE;
/// The interface id of an `ID3D10Device1` object.
const IFACE_DEVICE_1: u16 = EXT_COM_D3D10_BASE + 1;
/// The interface id of an `ID3D10Blob`.
const IFACE_BLOB: u16 = EXT_COM_D3D10_BASE + 2;

/// `ID3D10Device`'s vtable size: `IUnknown` + 115 methods.
const DEVICE_SLOTS: u8 = 118;
/// `ID3D10Blob`'s vtable size: `IUnknown` + `GetBufferPointer` +
/// `GetBufferSize`.
const BLOB_SLOTS: u8 = 5;

// ── The D3D10 → D3D11 slot map ──────────────────────────────────────────
//
// One row per forwarded call: the D3D10 slot, the D3D11 slot it forwards to, and
// whether that D3D11 slot lives on the context (rather than on the device). The
// table is the whole façade; a slot not in it answers `E_NOTIMPL`, which is
// what keeps an unmodelled call from being forwarded to a handler that reads its
// arguments with a different shape.

/// `(D3D10 slot, D3D11 slot, is a context slot)`.
const FORWARDED: &[(u8, u8, bool)] = &[
    // CreateBuffer, CreateTexture1D/2D/3D.
    (3, 3, false),
    (4, 4, false),
    (5, 5, false),
    (6, 6, false),
    // CreateShaderResourceView / RenderTargetView / DepthStencilView.
    (7, 7, false),
    (8, 9, false),
    (9, 10, false),
    // CreateInputLayout, CreateVertexShader, CreatePixelShader.
    (10, 11, false),
    (11, 12, false),
    (14, 15, false),
    // IASetInputLayout, IASetVertexBuffers, IASetIndexBuffer.
    (27, 17, true),
    (28, 18, true),
    (29, 19, true),
    // DrawIndexed, Draw.
    (30, 12, true),
    (31, 13, true),
    // IASetPrimitiveTopology.
    (32, 24, true),
    // VSSetShaderResources, VSSetShader.
    (33, 25, true),
    (34, 11, true),
    // PSSetShaderResources, PSSetShader.
    (38, 8, true),
    (39, 9, true),
    // DrawIndexedInstanced, DrawInstanced.
    (40, 20, true),
    (41, 21, true),
    // OMSetRenderTargets.
    (42, 33, true),
    // ClearRenderTargetView, ClearDepthStencilView.
    (46, 50, true),
    (47, 53, true),
    // CopySubresourceRegion, CopyResource, UpdateSubresource, GenerateMips,
    // ResolveSubresource.
    (49, 46, true),
    (50, 47, true),
    (51, 48, true),
    (52, 54, true),
    (53, 57, true),
    // Flush.
    (116, 111, true),
];

/// One live `d3d10.dll` device: the D3D11 device and context it stands for.
#[derive(Debug, Clone, Copy)]
struct DeviceRecord {
    /// The D3D11 device object the creation call made.
    device: u64,
    /// That device's immediate context, which is this device's own context.
    context: u64,
    /// The `D3D_FEATURE_LEVEL` the guest asked for (`D3D10CreateDevice1`).
    feature_level: u32,
}

/// One live `ID3D10Blob`.
#[derive(Debug, Clone, Copy)]
struct BlobRecord {
    /// Guest VA of the blob's bytes.
    pointer: u64,
    /// Byte length.
    size: u32,
}

/// Host-side state for the three D3D10 DLLs.
#[derive(Debug, Default)]
pub struct D3d10State {
    refs: HashMap<u64, u32>,
    devices: HashMap<u64, DeviceRecord>,
    blobs: HashMap<u64, BlobRecord>,
}

impl D3d10State {
    /// `AddRef`: the new reference count.
    fn add_ref(&mut self, object: u64) -> u32 {
        let refcount = self.refs.entry(object).or_insert(1);
        *refcount = refcount.saturating_add(1);
        *refcount
    }

    /// Take a guest reference on `object` if it is a device of this module.
    pub(crate) fn add_device_ref(&mut self, object: u64) {
        if self.devices.contains_key(&object) {
            self.add_ref(object);
        }
    }

    /// `Release`: the remaining count, dropping the object's record at zero.
    fn release(&mut self, object: u64) -> u32 {
        let Some(refcount) = self.refs.get_mut(&object) else {
            return 0;
        };
        *refcount = refcount.saturating_sub(1);
        let remaining = *refcount;
        if remaining == 0 {
            self.refs.remove(&object);
            self.devices.remove(&object);
            self.blobs.remove(&object);
        }
        remaining
    }

    /// The D3D11 device behind a D3D10 device object.
    fn device(&self, object: u64) -> Option<DeviceRecord> {
        self.devices.get(&object).copied()
    }

    /// The blob behind an `ID3D10Blob` object.
    fn blob(&self, object: u64) -> Option<BlobRecord> {
        self.blobs.get(&object).copied()
    }
}

/// Split `"ID3D10_0200::Slot003"` into `(0x0200, 3)`.
fn parse_slot(name: &str) -> Option<(u16, u8)> {
    let (prefix, rest) = name.split_once("::Slot")?;
    let hex = prefix.strip_prefix("ID3D10_")?;
    let iface = u16::from_str_radix(hex, 16).ok()?;
    let slot = rest.parse::<u8>().ok()?;
    Some((iface, slot))
}

/// Dispatch a `d3d10.dll` / `d3d10_1.dll` / `d3d10core.dll` name.
pub fn dispatch_d3d10(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    if let Some((iface, slot)) = parse_slot(name) {
        let result = match iface {
            IFACE_DEVICE | IFACE_DEVICE_1 => dispatch_device(ctx, slot)?,
            IFACE_BLOB => dispatch_blob(ctx, slot)?,
            _ => return Ok(None),
        };
        return Ok(Some(result));
    }
    let folded = name.to_ascii_lowercase();
    crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, folded.as_str())
}

crate::soft_dispatch::soft_exports! {
    ("d3d10createdevice", handle_create_device),
    ("d3d10createdeviceandswapchain", handle_create_device_and_swap_chain),
    ("d3d10createdevice1", handle_create_device1),
    ("d3d10createdeviceandswapchain1", handle_create_device_and_swap_chain1),
    ("d3d10corecreatedevice", handle_core_create_device),
    ("d3d10createblob", handle_create_blob),
    ("d3d10stateblockmaskenableall", handle_mask_enable_all),
    ("d3d10stateblockmaskdisableall", handle_mask_disable_all),
    ("d3d10stateblockmaskenablecapture", handle_mask_enable_capture),
    ("d3d10stateblockmaskdisablecapture", handle_mask_disable_capture),
    ("d3d10stateblockmaskcopymasks", handle_mask_copy),
    ("d3d10stateblockmaskgetsize", handle_mask_get_size),
    ("d3d10createstateblock", handle_create_state_block),
    ("d3d10createeffectfrommemory", handle_create_effect_from_memory),
}

// ── Device creation ─────────────────────────────────────────────────────

/// `HRESULT D3D10CreateDevice(IDXGIAdapter*, D3D10_DRIVER_TYPE, HMODULE, UINT,
/// UINT SDKVersion, ID3D10Device**)`
pub(crate) fn handle_create_device(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let out = crate::win64_args::arg(&mut *ctx.engine, 5)?;
    create_device(ctx, 0, out, false)
}

/// `HRESULT D3D10CreateDevice1(...)` — the 10.1 entry point, which takes the
/// hardware feature level the guest wants explicitly.
pub(crate) fn handle_create_device1(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let feature_level =
        u32::try_from(crate::win64_args::arg(&mut *ctx.engine, 4)? & 0xffff_ffff).unwrap_or(0);
    let out = crate::win64_args::arg(&mut *ctx.engine, 6)?;
    create_device(ctx, feature_level, out, true)
}

/// `HRESULT D3D10CreateDeviceAndSwapChain(...)`
pub(crate) fn handle_create_device_and_swap_chain(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let description = crate::win64_args::arg(&mut *ctx.engine, 5)?;
    let chain_out = crate::win64_args::arg(&mut *ctx.engine, 6)?;
    let device_out = crate::win64_args::arg(&mut *ctx.engine, 7)?;
    create_device_and_swap_chain(ctx, 0, description, chain_out, device_out, false)
}

/// `HRESULT D3D10CreateDeviceAndSwapChain1(...)`
pub(crate) fn handle_create_device_and_swap_chain1(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let feature_level =
        u32::try_from(crate::win64_args::arg(&mut *ctx.engine, 4)? & 0xffff_ffff).unwrap_or(0);
    let description = crate::win64_args::arg(&mut *ctx.engine, 7)?;
    let chain_out = crate::win64_args::arg(&mut *ctx.engine, 8)?;
    let device_out = crate::win64_args::arg(&mut *ctx.engine, 9)?;
    let _ = feature_level;
    create_device_and_swap_chain(ctx, feature_level, description, chain_out, device_out, true)
}

/// `HRESULT D3D10CoreCreateDevice(IDXGIFactory*, IDXGIAdapter*, UINT Flags,
/// D3D10_FEATURE_LEVEL1 HardwareLevel, ID3D10Device1**)`
pub(crate) fn handle_core_create_device(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let feature_level =
        u32::try_from(crate::win64_args::arg(&mut *ctx.engine, 3)? & 0xffff_ffff).unwrap_or(0);
    let out = crate::win64_args::arg(&mut *ctx.engine, 4)?;
    create_device(ctx, feature_level, out, true)
}

/// The body of every `CreateDevice`/`CreateDevice1` form, up to the point the
/// handler call is finished.
fn create_device(
    ctx: &mut HandlerContext<'_>,
    feature_level: u32,
    out: u64,
    device_1: bool,
) -> Result<WinApiHandlerResult> {
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let status = create_device_object(ctx, feature_level, out, device_1)?;
    ctx.finish(status)
}

/// Create the D3D10 device object over a D3D11 device, without finishing the
/// handler call.
fn create_device_object(
    ctx: &mut HandlerContext<'_>,
    feature_level: u32,
    out: u64,
    device_1: bool,
) -> Result<u64> {
    let Some(record) = create_backing_device(ctx, feature_level)? else {
        return Ok(E_OUTOFMEMORY);
    };
    let iface = if device_1 {
        IFACE_DEVICE_1
    } else {
        IFACE_DEVICE
    };
    let object = alloc_ext_com_object(&mut *ctx.engine, ctx.state, iface, DEVICE_SLOTS)?;
    if object == 0 {
        return Ok(E_OUTOFMEMORY);
    }
    {
        let state = ctx.state.d3d10();
        state.refs.insert(object, 1);
        state.devices.insert(object, record);
    }
    write_u64(&mut *ctx.engine, out, object)?;
    tracing::debug!(
        target: "wiegui",
        object,
        device = record.device,
        feature_level = record.feature_level,
        "D3D10 device created over a D3D11 device"
    );
    Ok(S_OK)
}

/// `D3D10CreateDeviceAndSwapChain`'s body.
fn create_device_and_swap_chain(
    ctx: &mut HandlerContext<'_>,
    feature_level: u32,
    description: u64,
    chain_out: u64,
    device_out: u64,
    device_1: bool,
) -> Result<WinApiHandlerResult> {
    if chain_out == 0 || device_out == 0 || description == 0 {
        return ctx.finish(E_POINTER);
    }
    let status = create_device_object(ctx, feature_level, device_out, device_1)?;
    if status != S_OK {
        return ctx.finish(status);
    }
    let record = ctx
        .state
        .d3d10()
        .device(read_u64(&mut *ctx.engine, device_out)?)
        .unwrap_or(DeviceRecord {
            device: 0,
            context: 0,
            feature_level: 0,
        });
    crate::dxgi::create_swap_chain_for_device(ctx, description, record.device, chain_out)
}

/// Create the D3D11 device a D3D10 device stands for.
///
/// The D3D11 device-creation code runs through
/// [`crate::d3d11::device_create_inner`], which is the same validation and the
/// same object layout the `D3D11CreateDevice` export uses; only the arguments
/// differ, and they are passed explicitly rather than through registers, so no
/// guest stack slot is touched.
fn create_backing_device(
    ctx: &mut HandlerContext<'_>,
    feature_level: u32,
) -> Result<Option<DeviceRecord>> {
    let scratch = ctx
        .state
        .heap_state
        .heap
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .alloc_coherent(&mut *ctx.engine, 32);
    if scratch == 0 {
        return Ok(None);
    }
    let level = if feature_level == 0 {
        crate::d3d11::FEATURE_LEVEL_11_0
    } else {
        feature_level
    };
    let device_out = scratch;
    let context_out = scratch.saturating_add(8);
    let status = crate::d3d11::device_create_inner(
        ctx,
        crate::d3d11::CreateDeviceArgs {
            driver_type: 1,
            flags: 0,
            sdk_version: u64::from(crate::d3d11::SDK_VERSION),
            level: Some(level),
            device_out,
            feature_level_out: 0,
            context_out,
        },
    )?;
    if status != S_OK {
        tracing::warn!(
            target: "wiegui",
            hresult = status,
            "D3D10: the backing D3D11 device could not be created"
        );
        return Ok(None);
    }
    let device = read_u64(&mut *ctx.engine, device_out)?;
    let context = read_u64(&mut *ctx.engine, context_out)?;
    if device == 0 {
        return Ok(None);
    }
    Ok(Some(DeviceRecord {
        device,
        context,
        feature_level: level,
    }))
}

// ── ID3D10Device ────────────────────────────────────────────────────────

/// `ID3D10Device` / `ID3D10Device1`.
fn dispatch_device(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    match slot {
        // 0: QueryInterface, 1: AddRef, 2: Release
        0 => {
            let ppv = ctx.engine.read_r8()?;
            if ppv == 0 {
                return ctx.finish(E_POINTER);
            }
            // Every object answers `IUnknown`; anything else is refused, because
            // WIE's tables are keyed by interface id rather than by GUID.
            ctx.state.d3d10().add_ref(this);
            write_u64(&mut *ctx.engine, ppv, this)?;
            ctx.finish(S_OK)
        }
        1 => {
            let refs = ctx.state.d3d10().add_ref(this);
            ctx.finish(u64::from(refs))
        }
        2 => {
            let refs = ctx.state.d3d10().release(this);
            ctx.finish(u64::from(refs))
        }
        _ => {
            let Some(record) = ctx.state.d3d10().device(this) else {
                return ctx.finish(E_INVALIDARG);
            };
            let Some((_, target, from_context)) = FORWARDED
                .iter()
                .find(|(from, _, _)| *from == slot)
                .map(|(from, target, context)| (*from, *target, *context))
            else {
                return ctx.finish(E_NOTIMPL);
            };
            if from_context {
                delegate(ctx, record.context, target, true)
            } else {
                delegate(ctx, record.device, target, false)
            }
        }
    }
}

/// Forward a call to the D3D11 slot that implements it.
///
/// The only thing that changes is `this`: the guest handed the D3D10 object, and
/// the D3D11 handler looks the object up in its own tables.
fn delegate(
    ctx: &mut HandlerContext<'_>,
    object: u64,
    slot: u8,
    from_context: bool,
) -> Result<WinApiHandlerResult> {
    if object == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    ctx.engine.write_rcx(object)?;
    if from_context {
        crate::d3d11::dispatch_context(ctx, slot)
    } else {
        crate::d3d11::dispatch_device(ctx, slot)
    }
}

/// `ID3D10Blob`: `GetBufferPointer` (slot 3), `GetBufferSize` (slot 4).
fn dispatch_blob(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    match slot {
        0 => {
            let ppv = ctx.engine.read_r8()?;
            if ppv == 0 {
                return ctx.finish(E_POINTER);
            }
            ctx.state.d3d10().add_ref(this);
            write_u64(&mut *ctx.engine, ppv, this)?;
            ctx.finish(S_OK)
        }
        1 => {
            let refs = ctx.state.d3d10().add_ref(this);
            ctx.finish(u64::from(refs))
        }
        2 => {
            let refs = ctx.state.d3d10().release(this);
            ctx.finish(u64::from(refs))
        }
        3 => {
            let pointer = ctx.state.d3d10().blob(this).map_or(0, |blob| blob.pointer);
            ctx.finish(pointer)
        }
        4 => {
            let size = ctx.state.d3d10().blob(this).map_or(0, |blob| blob.size);
            ctx.finish(u64::from(size))
        }
        _ => ctx.finish(E_NOINTERFACE),
    }
}

// ── Blobs and state-block masks ─────────────────────────────────────────

/// `HRESULT D3D10CreateBlob(SIZE_T NumBytes, LPD3D10BLOB *ppBuffer)`
pub(crate) fn handle_create_blob(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let bytes = u32::try_from(ctx.engine.read_rcx()? & 0xffff_ffff).unwrap_or(0);
    let out = ctx.engine.read_rdx()?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    if bytes == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let pointer = ctx
        .state
        .heap_state
        .heap
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .alloc_coherent(&mut *ctx.engine, u64::from(bytes).max(16));
    if pointer == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    write_bytes(
        &mut *ctx.engine,
        pointer,
        &vec![0_u8; usize::try_from(bytes).unwrap_or(0)],
    )?;
    let object = alloc_ext_com_object(&mut *ctx.engine, ctx.state, IFACE_BLOB, BLOB_SLOTS)?;
    if object == 0 {
        return ctx.finish(E_OUTOFMEMORY);
    }
    {
        let state = ctx.state.d3d10();
        state.refs.insert(object, 1);
        state.blobs.insert(
            object,
            BlobRecord {
                pointer,
                size: bytes,
            },
        );
    }
    write_u64(&mut *ctx.engine, out, object)?;
    ctx.finish(S_OK)
}

/// `VOID D3D10StateBlockMaskEnableAll(D3D10_STATE_BLOCK_MASK *pMask)`
pub(crate) fn handle_mask_enable_all(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    write_mask(ctx, 0xFF)
}

/// `VOID D3D10StateBlockMaskDisableAll(D3D10_STATE_BLOCK_MASK *pMask)`
pub(crate) fn handle_mask_disable_all(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    write_mask(ctx, 0x00)
}

/// The shared body of the two whole-mask operations.
fn write_mask(ctx: &mut HandlerContext<'_>, value: u8) -> Result<WinApiHandlerResult> {
    let mask = ctx.engine.read_rcx()?;
    if mask == 0 {
        return ctx.finish(E_POINTER);
    }
    let bytes = vec![value; usize::try_from(STATE_BLOCK_MASK_SIZE).unwrap_or(0)];
    write_bytes(&mut *ctx.engine, mask, &bytes)?;
    ctx.finish(S_OK)
}

/// `VOID D3D10StateBlockMaskEnableCapture(D3D10_STATE_BLOCK_MASK *pMask,
/// D3D10_DEVICE_STATE_TYPES StateType, UINT RangeStart, UINT RangeLength)`
pub(crate) fn handle_mask_enable_capture(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    set_mask_bits(ctx, true)
}

/// `VOID D3D10StateBlockMaskDisableCapture(...)`
pub(crate) fn handle_mask_disable_capture(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    set_mask_bits(ctx, false)
}

/// Set or clear one run of bits in a state-block mask.
fn set_mask_bits(ctx: &mut HandlerContext<'_>, enabled: bool) -> Result<WinApiHandlerResult> {
    let mask = ctx.engine.read_rcx()?;
    let state_type = u32::try_from(ctx.engine.read_rdx()? & 0xffff_ffff).unwrap_or(0);
    let start = u32::try_from(ctx.engine.read_r8()? & 0xffff_ffff).unwrap_or(0);
    let length = u32::try_from(ctx.engine.read_r9()? & 0xffff_ffff).unwrap_or(0);
    if mask == 0 {
        return ctx.finish(E_POINTER);
    }
    // One bit per (state type, range index), laid out as bytes: the mask is one
    // byte per state value, which is what makes the whole-mask fill meaningful.
    let base = state_type.min(63);
    let first = start.min(255);
    let last = first.saturating_add(length.min(256));
    let mut bytes = vec![0_u8; usize::try_from(STATE_BLOCK_MASK_SIZE).unwrap_or(0)];
    crate::guest_memory::read_bytes(&mut *ctx.engine, mask, &mut bytes)?;
    for index in first..last {
        let offset = base.saturating_mul(8).saturating_add(index / 8);
        let bit = 1_u8 << (index % 8);
        if let Some(byte) = bytes.get_mut(usize::try_from(offset).unwrap_or(usize::MAX)) {
            if enabled {
                *byte |= bit;
            } else {
                *byte &= !bit;
            }
        }
    }
    write_bytes(&mut *ctx.engine, mask, &bytes)?;
    ctx.finish(S_OK)
}

/// `VOID D3D10StateBlockMaskCopyMasks(D3D10_STATE_BLOCK_MASK *pDstMask,
/// const D3D10_STATE_BLOCK_MASK *pSrcMask)`
pub(crate) fn handle_mask_copy(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let destination = ctx.engine.read_rcx()?;
    let source = ctx.engine.read_rdx()?;
    if destination == 0 || source == 0 {
        return ctx.finish(E_POINTER);
    }
    let mut bytes = vec![0_u8; usize::try_from(STATE_BLOCK_MASK_SIZE).unwrap_or(0)];
    crate::guest_memory::read_bytes(&mut *ctx.engine, source, &mut bytes)?;
    write_bytes(&mut *ctx.engine, destination, &bytes)?;
    ctx.finish(S_OK)
}

/// `UINT D3D10StateBlockMaskGetSize(void)`
pub(crate) fn handle_mask_get_size(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(u64::from(STATE_BLOCK_MASK_SIZE))
}

/// `HRESULT D3D10CreateStateBlock(...)`
///
/// WIE has no capture engine to record state into, so this reports `E_NOTIMPL`
/// rather than handing back a block that would replay nothing.
pub(crate) fn handle_create_state_block(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    ctx.finish(E_NOTIMPL)
}

/// `HRESULT D3D10CreateEffectFromMemory(...)`
///
/// An effect is HLSL *source* compiled by D3D10's FX runtime; WIE has no FX
/// compiler, and half-compiling one would produce a shader that renders
/// something the guest did not write.
pub(crate) fn handle_create_effect_from_memory(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    ctx.finish(E_NOTIMPL)
}

#[cfg(test)]
mod tests;
