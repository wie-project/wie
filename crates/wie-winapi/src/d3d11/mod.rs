//! `d3d11.dll`: the Direct3D 11 device, its resources and its contexts, on top
//! of `safe-metal` and [`crate::gpu::shader`].
//!
//! # What this module is
//!
//! | file | responsibility |
//! |---|---|
//! | this module | the extended-COM interface ids, the D3D constants a handler compares against, the slot router, and the export census |
//! | [`state`] | the live objects: resources with their CPU mirror, views, shaders, pipeline states, queries, devices and contexts |
//! | [`device`] | `D3D11CreateDevice*` and the `ID3D11Device` slots, including `Create*Shader` (DXBC → MSL) |
//! | [`context`] | `ID3D11DeviceContext` / `ID3D11CommandList`: bindings, draws, dispatch, `Map`/`Unmap`, copies, queries |
//! | [`geometry`] | the geometry pre-pass: the vertex/geometry pair as two compute kernels, and the buffers they expand into |
//! | [`render`] | the GPU replay: pipeline caches and the two-phase submit |
//! | [`encode`] | the encoder half of the replay: passes, draws, dispatches, blits |
//! | [`formats`] | the D3D → Metal enumerations both halves of the replay share |
//!
//! # Where the objects live on the guest side
//!
//! Every COM object is an extended-COM vtable in
//! [`EXT_COM_D3D11_BASE`]`..=0x01FF`, which
//! [`crate::fake_va::ext_com_library_and_prefix`] already routes to
//! `"d3d11.dll"` with `"ID3D11_{iface:04X}::Slot{slot:03}"` names. The hex id in
//! the name is what makes two interfaces of the family distinguishable at the
//! same slot — `QueryInterface` exists on all of them — so the router matches on
//! the id and only then on the slot.
//!
//! # Execution model
//!
//! The immediate context submits each command to Metal as the guest issues it;
//! a deferred context records the same [`state::Command`] values without
//! submitting, and `FinishCommandList` / `ExecuteCommandList` move them between
//! contexts. One implementation covers both, which is the point: a command list
//! replays through exactly the path an immediate draw takes.
//!
//! Rendering happens on the swap chain's [`crate::gpu::RenderTarget`] when the
//! bound attachment is a backbuffer (resolved by [`crate::dxgi`] at `GetBuffer`
//! time) and on an offscreen Metal texture otherwise.
//!
//! # Deliberate limits
//!
//! * A geometry shader is emulated rather than refused: [`geometry`] lowers the
//!   vertex/geometry pair into two compute kernels that expand the primitive
//!   stream into buffers, and the draw that follows renders them through a
//!   pass-through vertex stage. What the emulation cannot express — a second
//!   output stream, a geometry shader with its own UAVs, a strip or instanced
//!   input, an indirect draw — is refused by name and the draw is a no-op.
//! * Hull and domain shaders are created and can be bound, but macOS Metal has
//!   no tessellation: the front end refuses their bytecode, so a draw through one
//!   is a no-op and the refusal is logged once.
//! * MSAA is modelled as a real Metal multisampled attachment: a texture whose
//!   `SampleDesc.Count` is 2, 4 or 8 is created as `MTLTextureType2DMultisample`
//!   with private storage, and `ResolveSubresource` both averages the samples into
//!   the resource's CPU mirror and records a Metal multisample resolve so a target
//!   the GPU drew into resolves on the GPU as well. A multisampled texture cannot
//!   be mapped or updated from the CPU, which is D3D11's own rule.
//! * Copies and `Map`/`Unmap` are applied to the resource's CPU mirror, which is
//!   the source of truth the GPU copy is uploaded from (`safe-metal`'s
//!   texture-to-texture blit needs `objc2-metal` types this crate cannot name).
//! * A vertex shader whose inputs skip a register (`v0`, `v2`) gets a positional
//!   Metal attribute list with the gap filled by an element the draw already
//!   feeds, because Metal numbers attributes by position and the shader names
//!   them by register. An input past `v30` has no Metal slot, so such a draw
//!   binds no vertex stream rather than the wrong one.

mod commands;
mod context;
mod device;
mod dynamic;
mod encode;
mod formats;
mod geometry;
mod render;
mod resources;
pub(crate) mod state;
mod tessellation;

#[cfg(test)]
mod test_blob;
#[cfg(test)]
mod tests;

pub use state::D3d11State;

pub(crate) use context::dispatch_context;
pub(crate) use device::create_backbuffer_texture;
pub(crate) use device::{CreateDeviceArgs, create_device_inner as device_create_inner};
pub(crate) use device::{
    dispatch_device, handle_core_create_device, handle_core_create_layered_device,
    handle_core_get_layered_device_size, handle_core_register_layers,
    handle_create_d3d11_device_from_dxgi_device, handle_create_d3d11_surface_from_dxgi_surface,
    handle_create_device, handle_create_device_and_swap_chain, handle_d3d11_on_12_create_device,
};

use anyhow::Result;

use crate::fake_va::EXT_COM_D3D11_BASE;
use crate::host_com::alloc_ext_com_object;
use crate::win64_args::{ArgReg, read_arg};
use crate::{HandlerContext, WinApiHandlerResult};

// ── HRESULTs ────────────────────────────────────────────────────────────
//
// D3D11 answers HRESULTs. Named here because every handler below returns one,
// and because the D3D11 error space (`DXGI_ERROR_*`, `E_FAIL`, the
// `D3DERR_INVALIDCALL` a debug layer reports) is not Win32 error codes.

/// `S_OK`.
pub(crate) const S_OK: u64 = 0x0000_0000;
/// `E_NOTIMPL`.
pub(crate) const E_NOTIMPL: u64 = 0x8000_4001;
/// `E_NOINTERFACE`.
pub(crate) const E_NOINTERFACE: u64 = 0x8000_4002;
/// `E_POINTER`.
pub(crate) const E_POINTER: u64 = 0x8000_4003;
/// `E_FAIL`.
pub(crate) const E_FAIL: u64 = 0x8000_4005;
/// `E_INVALIDARG`.
pub(crate) const E_INVALIDARG: u64 = 0x8007_0057;
/// `E_OUTOFMEMORY`.
pub(crate) const E_OUTOFMEMORY: u64 = 0x8007_000E;
/// `DXGI_ERROR_INVALID_CALL`.
pub(crate) const DXGI_ERROR_INVALID_CALL: u64 = 0x887A_0001;
/// `DXGI_ERROR_UNSUPPORTED`.
pub(crate) const DXGI_ERROR_UNSUPPORTED: u64 = 0x887A_0004;

// ── Feature levels ──────────────────────────────────────────────────────

/// `D3D_FEATURE_LEVEL_11_1`.
pub(crate) const FEATURE_LEVEL_11_1: u32 = 0xB100;
/// `D3D_FEATURE_LEVEL_11_0`.
pub(crate) const FEATURE_LEVEL_11_0: u32 = 0xB000;
/// `D3D_FEATURE_LEVEL_10_1`.
pub(crate) const FEATURE_LEVEL_10_1: u32 = 0xA100;
/// `D3D_FEATURE_LEVEL_10_0`.
pub(crate) const FEATURE_LEVEL_10_0: u32 = 0xA000;
/// `D3D_FEATURE_LEVEL_9_3`.
pub(crate) const FEATURE_LEVEL_9_3: u32 = 0x9300;
/// `D3D_FEATURE_LEVEL_9_2`.
pub(crate) const FEATURE_LEVEL_9_2: u32 = 0x9200;
/// `D3D_FEATURE_LEVEL_9_1`.
pub(crate) const FEATURE_LEVEL_9_1: u32 = 0x9100;

/// The feature level WIE reports: what Metal on Apple silicon actually offers.
///
/// `11_1` is the floor D3D11's own documentation puts on compute-shader UAVs at
/// every shader stage, and it is what this device implements.
pub(crate) const FEATURE_LEVEL: u32 = FEATURE_LEVEL_11_1;

// ── D3D11 constants ─────────────────────────────────────────────────────

/// `D3D11_SDK_VERSION`.
pub(crate) const SDK_VERSION: u32 = 7;
/// `D3D_DRIVER_TYPE_HARDWARE`.
pub(crate) const DRIVER_TYPE_HARDWARE: u32 = 1;
/// `D3D_DRIVER_TYPE_UNKNOWN`.
pub(crate) const DRIVER_TYPE_UNKNOWN: u32 = 0;
/// `D3D11_CREATE_DEVICE_DEBUG`.
pub(crate) const CREATE_DEVICE_DEBUG: u32 = 2;
/// `D3D11_CREATE_DEVICE_SINGLETHREADED`.
pub(crate) const CREATE_DEVICE_SINGLETHREADED: u32 = 0x20;
/// `D3D11_USAGE_DEFAULT`.
pub(crate) const USAGE_DEFAULT: u32 = 0;
/// Give a guest heap block back.
fn free_block(ctx: &mut HandlerContext<'_>, block: u64) {
    ctx.state
        .heap_state
        .heap
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .free_coherent(&mut *ctx.engine, block);
}

/// `D3D11_MAP_READ`.
pub(crate) const MAP_READ: u32 = 1;
/// `DXGI_FORMAT_UNKNOWN`.
pub(crate) const FORMAT_UNKNOWN: u32 = 0;

/// The `IDXGIObject` / `IUnknown` slots every object answers before its own.
pub(crate) const IUNKNOWN_SLOTS: u8 = 3;

/// The `ID3D11DeviceChild` slots every device child answers after `IUnknown`.
pub(crate) const DEVICE_CHILD_SLOTS: u8 = 4;

/// The `ID3D11Resource` slots every resource answers after `ID3D11DeviceChild`.
pub(crate) const RESOURCE_SLOTS: u8 = 3;

// ── Extended-COM interface ids ──────────────────────────────────────────
//
// One id per interface, all offsets from `EXT_COM_D3D11_BASE` so the family
// layout is visible at a glance and a new interface takes the next free id.

/// `ID3D11Device` (with the `…1` … `…5` ladder answering the same object).
pub(crate) const IFACE_DEVICE: u16 = EXT_COM_D3D11_BASE;
/// `ID3D11DeviceContext` (with its own `…1` … `…4` ladder).
pub(crate) const IFACE_DEVICE_CONTEXT: u16 = EXT_COM_D3D11_BASE + 0x01;
/// `ID3D11Buffer`.
pub(crate) const IFACE_BUFFER: u16 = EXT_COM_D3D11_BASE + 0x02;
/// `ID3D11Texture1D`.
pub(crate) const IFACE_TEXTURE_1D: u16 = EXT_COM_D3D11_BASE + 0x03;
/// `ID3D11Texture2D`.
pub(crate) const IFACE_TEXTURE_2D: u16 = EXT_COM_D3D11_BASE + 0x04;
/// `ID3D11Texture3D`.
pub(crate) const IFACE_TEXTURE_3D: u16 = EXT_COM_D3D11_BASE + 0x05;
/// `ID3D11ShaderResourceView`.
pub(crate) const IFACE_SHADER_RESOURCE_VIEW: u16 = EXT_COM_D3D11_BASE + 0x06;
/// `ID3D11RenderTargetView`.
pub(crate) const IFACE_RENDER_TARGET_VIEW: u16 = EXT_COM_D3D11_BASE + 0x07;
/// `ID3D11DepthStencilView`.
pub(crate) const IFACE_DEPTH_STENCIL_VIEW: u16 = EXT_COM_D3D11_BASE + 0x08;
/// `ID3D11UnorderedAccessView`.
pub(crate) const IFACE_UNORDERED_ACCESS_VIEW: u16 = EXT_COM_D3D11_BASE + 0x09;
/// `ID3D11InputLayout`.
pub(crate) const IFACE_INPUT_LAYOUT: u16 = EXT_COM_D3D11_BASE + 0x0A;
/// `ID3D11VertexShader`.
pub(crate) const IFACE_VERTEX_SHADER: u16 = EXT_COM_D3D11_BASE + 0x0B;
/// `ID3D11PixelShader`.
pub(crate) const IFACE_PIXEL_SHADER: u16 = EXT_COM_D3D11_BASE + 0x0C;
/// `ID3D11GeometryShader`.
pub(crate) const IFACE_GEOMETRY_SHADER: u16 = EXT_COM_D3D11_BASE + 0x0D;
/// `ID3D11HullShader`.
pub(crate) const IFACE_HULL_SHADER: u16 = EXT_COM_D3D11_BASE + 0x0E;
/// `ID3D11DomainShader`.
pub(crate) const IFACE_DOMAIN_SHADER: u16 = EXT_COM_D3D11_BASE + 0x0F;
/// `ID3D11ComputeShader`.
pub(crate) const IFACE_COMPUTE_SHADER: u16 = EXT_COM_D3D11_BASE + 0x10;
/// `ID3D11BlendState`.
pub(crate) const IFACE_BLEND_STATE: u16 = EXT_COM_D3D11_BASE + 0x11;
/// `ID3D11DepthStencilState`.
pub(crate) const IFACE_DEPTH_STENCIL_STATE: u16 = EXT_COM_D3D11_BASE + 0x12;
/// `ID3D11RasterizerState`.
pub(crate) const IFACE_RASTERIZER_STATE: u16 = EXT_COM_D3D11_BASE + 0x13;
/// `ID3D11SamplerState`.
pub(crate) const IFACE_SAMPLER_STATE: u16 = EXT_COM_D3D11_BASE + 0x14;
/// `ID3D11Query`.
pub(crate) const IFACE_QUERY: u16 = EXT_COM_D3D11_BASE + 0x15;
/// `ID3D11Predicate`.
pub(crate) const IFACE_PREDICATE: u16 = EXT_COM_D3D11_BASE + 0x16;
/// `ID3D11CommandList`.
pub(crate) const IFACE_COMMAND_LIST: u16 = EXT_COM_D3D11_BASE + 0x17;
/// `ID3D11ClassLinkage`.
pub(crate) const IFACE_CLASS_LINKAGE: u16 = EXT_COM_D3D11_BASE + 0x18;

// ── Vtable sizes ────────────────────────────────────────────────────────
//
// A vtable only has to cover the slots a handler answers; a slot past it is
// unreachable rather than wrong. These are the documented interface sizes.

/// `ID3D11Device`: `IUnknown` + 40 methods, then the seven
/// `ID3D11Device1` additions.
///
/// The ladder stops at `…Device1` deliberately: `…Device2` … `…Device5` add
/// methods whose parameter structs (`D3D11_TEXTURE2D_DESC1`,
/// `D3D11_RASTERIZER_DESC2`, the tiling pair) are not modelled, and answering
/// an interface whose vtable WIE does not size hands the guest a table it would
/// call past. A `QueryInterface` for `…Device2` and up stays `E_NOINTERFACE`.
pub(crate) const DEVICE_SLOTS: u8 = 50;
/// `ID3D11DeviceContext`: `IUnknown` + `ID3D11DeviceChild` + 108 methods (115
/// slots, per `d3d11.h`), then the nineteen `ID3D11DeviceContext1` additions.
pub(crate) const CONTEXT_SLOTS: u8 = 134;
/// `ID3D11Buffer`: `IUnknown` + `DeviceChild` + `Resource` + `GetDesc`.
pub(crate) const BUFFER_SLOTS: u8 = IUNKNOWN_SLOTS + DEVICE_CHILD_SLOTS + RESOURCE_SLOTS + 1;
/// `ID3D11Texture*`: as a buffer, with `GetDesc`.
pub(crate) const TEXTURE_SLOTS: u8 = BUFFER_SLOTS;
/// `ID3D11*View`: `IUnknown` + `DeviceChild` + `GetResource` + `GetDesc`.
pub(crate) const VIEW_SLOTS: u8 = IUNKNOWN_SLOTS + DEVICE_CHILD_SLOTS + 2;
/// `ID3D11InputLayout`: no extra methods.
pub(crate) const INPUT_LAYOUT_SLOTS: u8 = IUNKNOWN_SLOTS + DEVICE_CHILD_SLOTS;
/// `ID3D11*Shader`: no extra methods.
pub(crate) const SHADER_SLOTS: u8 = IUNKNOWN_SLOTS + DEVICE_CHILD_SLOTS;
/// `ID3D11*State`: `GetDesc` only.
pub(crate) const STATE_SLOTS: u8 = IUNKNOWN_SLOTS + DEVICE_CHILD_SLOTS + 1;
/// `ID3D11Query` / `ID3D11Predicate`.
pub(crate) const QUERY_SLOTS: u8 = IUNKNOWN_SLOTS + DEVICE_CHILD_SLOTS + RESOURCE_SLOTS + 1;
/// `ID3D11CommandList`: `IUnknown` + `DeviceChild` + `GetContextFlags`.
pub(crate) const COMMAND_LIST_SLOTS: u8 = IUNKNOWN_SLOTS + DEVICE_CHILD_SLOTS + 1;
/// `ID3D11ClassLinkage`: no extra methods.
pub(crate) const CLASS_LINKAGE_SLOTS: u8 = IUNKNOWN_SLOTS + DEVICE_CHILD_SLOTS;

/// The interface ids this module hands out, with the vtable size of each.
///
/// One table so a `QueryInterface` for a related interface and the object a
/// creation call allocates can never disagree about the size.
pub(crate) const IFACE_SLOTS: &[(u16, u8)] = &[
    (IFACE_DEVICE, DEVICE_SLOTS),
    (IFACE_DEVICE_CONTEXT, CONTEXT_SLOTS),
    (IFACE_BUFFER, BUFFER_SLOTS),
    (IFACE_TEXTURE_1D, TEXTURE_SLOTS),
    (IFACE_TEXTURE_2D, TEXTURE_SLOTS),
    (IFACE_TEXTURE_3D, TEXTURE_SLOTS),
    (IFACE_SHADER_RESOURCE_VIEW, VIEW_SLOTS),
    (IFACE_RENDER_TARGET_VIEW, VIEW_SLOTS),
    (IFACE_DEPTH_STENCIL_VIEW, VIEW_SLOTS),
    (IFACE_UNORDERED_ACCESS_VIEW, VIEW_SLOTS),
    (IFACE_INPUT_LAYOUT, INPUT_LAYOUT_SLOTS),
    (IFACE_VERTEX_SHADER, SHADER_SLOTS),
    (IFACE_PIXEL_SHADER, SHADER_SLOTS),
    (IFACE_GEOMETRY_SHADER, SHADER_SLOTS),
    (IFACE_HULL_SHADER, SHADER_SLOTS),
    (IFACE_DOMAIN_SHADER, SHADER_SLOTS),
    (IFACE_COMPUTE_SHADER, SHADER_SLOTS),
    (IFACE_BLEND_STATE, STATE_SLOTS),
    (IFACE_DEPTH_STENCIL_STATE, STATE_SLOTS),
    (IFACE_RASTERIZER_STATE, STATE_SLOTS),
    (IFACE_SAMPLER_STATE, STATE_SLOTS),
    (IFACE_QUERY, QUERY_SLOTS),
    (IFACE_PREDICATE, QUERY_SLOTS),
    (IFACE_COMMAND_LIST, COMMAND_LIST_SLOTS),
    (IFACE_CLASS_LINKAGE, CLASS_LINKAGE_SLOTS),
    (device::IFACE_DXGI_DEVICE, device::DXGI_DEVICE_SLOTS),
    (device::IFACE_VIDEO_DEVICE, device::VIDEO_DEVICE_SLOTS),
    (device::IFACE_DXGI_RESOURCE, device::DXGI_RESOURCE_SLOTS),
    (
        device::IFACE_VIDEO_PROCESSOR_ENUMERATOR,
        device::VIDEO_PROCESSOR_ENUMERATOR_SLOTS,
    ),
];

// ── Interface identities ────────────────────────────────────────────────
//
// A `GUID` in memory is `{ u32, u16, u16, u8[8] }`, little-endian. COM requires
// an object to answer a `QueryInterface` for the interface it already is, and a
// guest uses that as a validity test — ANGLE's `egl::Display::initialize` QIs a
// device for `IID_ID3D11Device` and calls a refusal "Invalid D3D device passed
// into EGLDeviceEXT" — so the device and its immediate context answer their own
// names. The rest of the family answers `IUnknown` only; a guest reaching for an
// interface WIE does not model gets `E_NOINTERFACE`, which is the honest answer.

/// `IID_ID3D11Device` = `{DB6F6DDB-AC77-4E88-8253-819DF9BBF140}`.
pub(crate) const IID_ID3D11_DEVICE: [u8; 16] = [
    0xDB, 0x6D, 0x6F, 0xDB, 0x77, 0xAC, 0x88, 0x4E, 0x82, 0x53, 0x81, 0x9D, 0xF9, 0xBB, 0xF1, 0x40,
];

/// `IID_ID3D11Device1` = `{A04BFB29-08EF-43D6-A49C-A9BDBDCBE686}` (d3d11_1.h).
///
/// Answerable because [`DEVICE_SLOTS`] covers the seven methods `…Device1`
/// adds. ANGLE's `Device11` and Chromium's DirectComposition path both ask for
/// it, and a refusal is an answer they have to work around.
pub(crate) const IID_ID3D11_DEVICE1: [u8; 16] = [
    0x29, 0xFB, 0x4B, 0xA0, 0xEF, 0x08, 0xD6, 0x43, 0xA4, 0x9C, 0xA9, 0xBD, 0xBD, 0xCB, 0xE6, 0x86,
];

/// `IID_ID3D11DeviceContext` = `{C0BFA96C-E089-44FB-8EAF-26F8796190DA}`.
pub(crate) const IID_ID3D11_DEVICE_CONTEXT: [u8; 16] = [
    0x6C, 0xA9, 0xBF, 0xC0, 0x89, 0xE0, 0xFB, 0x44, 0x8E, 0xAF, 0x26, 0xF8, 0x79, 0x61, 0x90, 0xDA,
];

/// `IID_ID3D11DeviceContext1` = `{BB2C6FAA-B5FB-4082-8E6B-388B8CFA90E1}`.
///
/// Answerable because [`CONTEXT_SLOTS`] covers the nineteen methods `…Context1`
/// adds; a version whose vtable WIE does not size is refused rather than handed
/// out as a shorter table a guest would call past.
pub(crate) const IID_ID3D11_DEVICE_CONTEXT1: [u8; 16] = [
    0xAA, 0x6F, 0x2C, 0xBB, 0xFB, 0xB5, 0x82, 0x40, 0x8E, 0x6B, 0x38, 0x8B, 0x8C, 0xFA, 0x90, 0xE1,
];

/// `IID_ID3D11VideoDevice` = `{10EC4D5B-975A-4689-B9E4-D0AAC30FE333}` (d3d11.h).
///
/// Chromium's DirectComposition support `As`es every device for its
/// `ID3D11VideoDevice1` ladder (`GetGpuDriverOverlayInfo`,
/// `CheckVideoProcessorFormatSupport`) and logs an error when the query fails,
/// so the device hands out [`device::IFACE_VIDEO_DEVICE`] instead.
pub(crate) const IID_ID3D11_VIDEO_DEVICE: [u8; 16] = [
    0x5B, 0x4D, 0xEC, 0x10, 0x5A, 0x97, 0x89, 0x46, 0xB9, 0xE4, 0xD0, 0xAA, 0xC3, 0x0F, 0xE3, 0x33,
];

/// `IID_ID3D11VideoDevice1` = `{29DA1D51-1321-4454-804B-F5FC9F861F0F}`
/// (d3d11_1.h). Answerable because [`device::VIDEO_DEVICE_SLOTS`] covers the
/// four methods `…VideoDevice1` adds.
pub(crate) const IID_ID3D11_VIDEO_DEVICE1: [u8; 16] = [
    0x51, 0x1D, 0xDA, 0x29, 0x21, 0x13, 0x54, 0x44, 0x80, 0x4B, 0xF5, 0xFC, 0x9F, 0x86, 0x1F, 0x0F,
];

/// A `GUID`'s bytes in guest memory, from its fields as `d3d11.h` spells them.
const fn iid(data1: u32, data2: u16, data3: u16, data4: [u8; 8]) -> [u8; 16] {
    let [a, b, c, d] = data1.to_le_bytes();
    let [e, f] = data2.to_le_bytes();
    let [g, h] = data3.to_le_bytes();
    let [i, j, k, l, m, n, o, p] = data4;
    [a, b, c, d, e, f, g, h, i, j, k, l, m, n, o, p]
}

/// `IID_ID3D11DeviceChild`.
const IID_DEVICE_CHILD: [u8; 16] = iid(
    0x1841_E5C8,
    0x16B0,
    0x489B,
    [0xBC, 0xC8, 0x44, 0xCF, 0xB0, 0xD5, 0xDE, 0xAE],
);
/// `IID_ID3D11Resource`.
const IID_RESOURCE: [u8; 16] = iid(
    0xDC8E_63F3,
    0xD12B,
    0x4952,
    [0xB4, 0x7B, 0x5E, 0x45, 0x02, 0x6A, 0x86, 0x2D],
);
/// `IID_ID3D11View`.
const IID_VIEW: [u8; 16] = iid(
    0x839D_1216,
    0xBB2E,
    0x412B,
    [0xB7, 0xF4, 0xA9, 0xDB, 0xEB, 0xE0, 0x8E, 0xD1],
);
/// `IID_ID3D11Asynchronous`.
const IID_ASYNCHRONOUS: [u8; 16] = iid(
    0x4B35_D0CD,
    0x1E15,
    0x4258,
    [0x9C, 0x98, 0x1B, 0x13, 0x33, 0xF6, 0xDD, 0x3B],
);
/// `IID_ID3D11Query`.
const IID_QUERY: [u8; 16] = iid(
    0xD6C0_0747,
    0x87B7,
    0x425E,
    [0xB8, 0x4D, 0x44, 0xD1, 0x08, 0x56, 0x0A, 0xFD],
);

/// The IIDs each object answers as *its own* interface or a base of it, keyed by
/// interface id.
pub(crate) const OWN_IIDS: &[(u16, &[[u8; 16]])] = &[
    (IFACE_DEVICE, &[IID_ID3D11_DEVICE, IID_ID3D11_DEVICE1]),
    (
        IFACE_DEVICE_CONTEXT,
        &[
            IID_DEVICE_CHILD,
            IID_ID3D11_DEVICE_CONTEXT,
            IID_ID3D11_DEVICE_CONTEXT1,
        ],
    ),
    (
        IFACE_BUFFER,
        &[
            IID_DEVICE_CHILD,
            IID_RESOURCE,
            iid(
                0x4857_0B85,
                0xD1EE,
                0x4FCD,
                [0xA2, 0x50, 0xEB, 0x35, 0x07, 0x22, 0xB0, 0x37],
            ),
        ],
    ),
    (
        IFACE_TEXTURE_1D,
        &[
            IID_DEVICE_CHILD,
            IID_RESOURCE,
            iid(
                0xF8FB_5C27,
                0xC6B3,
                0x4F75,
                [0xA4, 0xC8, 0x43, 0x9A, 0xF2, 0xEF, 0x56, 0x4C],
            ),
        ],
    ),
    (
        IFACE_TEXTURE_2D,
        &[
            IID_DEVICE_CHILD,
            IID_RESOURCE,
            iid(
                0x6F15_AAF2,
                0xD208,
                0x4E89,
                [0x9A, 0xB4, 0x48, 0x95, 0x35, 0xD3, 0x4F, 0x9C],
            ),
        ],
    ),
    (
        IFACE_TEXTURE_3D,
        &[
            IID_DEVICE_CHILD,
            IID_RESOURCE,
            iid(
                0x037E_866E,
                0xF56D,
                0x4357,
                [0xA8, 0xAF, 0x9D, 0xAB, 0xBE, 0x6E, 0x25, 0x0E],
            ),
        ],
    ),
    (
        IFACE_SHADER_RESOURCE_VIEW,
        &[
            IID_DEVICE_CHILD,
            IID_VIEW,
            iid(
                0xB0E0_6FE0,
                0x8192,
                0x4E1A,
                [0xB1, 0xCA, 0x36, 0xD7, 0x41, 0x47, 0x10, 0xB2],
            ),
        ],
    ),
    (
        IFACE_RENDER_TARGET_VIEW,
        &[
            IID_DEVICE_CHILD,
            IID_VIEW,
            iid(
                0xDFDB_A067,
                0x0B8D,
                0x4865,
                [0x87, 0x5B, 0xD7, 0xB4, 0x51, 0x6C, 0xC1, 0x64],
            ),
        ],
    ),
    (
        IFACE_DEPTH_STENCIL_VIEW,
        &[
            IID_DEVICE_CHILD,
            IID_VIEW,
            iid(
                0x9FDA_C92A,
                0x1876,
                0x48C3,
                [0xAF, 0xAD, 0x25, 0xB9, 0x4F, 0x84, 0xA9, 0xB6],
            ),
        ],
    ),
    (
        IFACE_UNORDERED_ACCESS_VIEW,
        &[
            IID_DEVICE_CHILD,
            IID_VIEW,
            iid(
                0x28AC_F509,
                0x7F5C,
                0x48F6,
                [0x86, 0x11, 0xF3, 0x16, 0x01, 0x0A, 0x63, 0x80],
            ),
        ],
    ),
    (
        IFACE_INPUT_LAYOUT,
        &[
            IID_DEVICE_CHILD,
            iid(
                0xE481_9DDC,
                0x4CF0,
                0x4025,
                [0xBD, 0x26, 0x5D, 0xE8, 0x2A, 0x3E, 0x07, 0xB7],
            ),
        ],
    ),
    (
        IFACE_VERTEX_SHADER,
        &[
            IID_DEVICE_CHILD,
            iid(
                0x3B30_1D64,
                0xD678,
                0x4289,
                [0x88, 0x97, 0x22, 0xF8, 0x92, 0x8B, 0x72, 0xF3],
            ),
        ],
    ),
    (
        IFACE_PIXEL_SHADER,
        &[
            IID_DEVICE_CHILD,
            iid(
                0xEA82_E40D,
                0x51DC,
                0x4F33,
                [0x93, 0xD4, 0xDB, 0x7C, 0x91, 0x25, 0xAE, 0x8C],
            ),
        ],
    ),
    (
        IFACE_GEOMETRY_SHADER,
        &[
            IID_DEVICE_CHILD,
            iid(
                0x3832_5B96,
                0xEFFB,
                0x4022,
                [0xBA, 0x02, 0x2E, 0x79, 0x5B, 0x70, 0x27, 0x5C],
            ),
        ],
    ),
    (
        IFACE_HULL_SHADER,
        &[
            IID_DEVICE_CHILD,
            iid(
                0x8E5C_6061,
                0x628A,
                0x4C8E,
                [0x82, 0x64, 0xBB, 0xE4, 0x5C, 0xB3, 0xD5, 0xDD],
            ),
        ],
    ),
    (
        IFACE_DOMAIN_SHADER,
        &[
            IID_DEVICE_CHILD,
            iid(
                0xF582_C508,
                0x0F36,
                0x490C,
                [0x99, 0x77, 0x31, 0xEE, 0xCE, 0x26, 0x8C, 0xFA],
            ),
        ],
    ),
    (
        IFACE_COMPUTE_SHADER,
        &[
            IID_DEVICE_CHILD,
            iid(
                0x4F5B_196E,
                0xC2BD,
                0x495E,
                [0xBD, 0x01, 0x1F, 0xDE, 0xD3, 0x8E, 0x49, 0x69],
            ),
        ],
    ),
    (
        IFACE_BLEND_STATE,
        &[
            IID_DEVICE_CHILD,
            iid(
                0x75B6_8FAA,
                0x347D,
                0x4159,
                [0x8F, 0x45, 0xA0, 0x64, 0x0F, 0x01, 0xCD, 0x9A],
            ),
        ],
    ),
    (
        IFACE_DEPTH_STENCIL_STATE,
        &[
            IID_DEVICE_CHILD,
            iid(
                0x0382_3EFB,
                0x8D8F,
                0x4E1C,
                [0x9A, 0xA2, 0xF6, 0x4B, 0xB2, 0xCB, 0xFD, 0xF1],
            ),
        ],
    ),
    (
        IFACE_RASTERIZER_STATE,
        &[
            IID_DEVICE_CHILD,
            iid(
                0x9BB4_AB81,
                0xAB1A,
                0x4D8F,
                [0xB5, 0x06, 0xFC, 0x04, 0x20, 0x0B, 0x6E, 0xE7],
            ),
        ],
    ),
    (
        IFACE_SAMPLER_STATE,
        &[
            IID_DEVICE_CHILD,
            iid(
                0xDA6F_EA51,
                0x564C,
                0x4487,
                [0x98, 0x10, 0xF0, 0xD0, 0xF9, 0xB4, 0xE3, 0xA5],
            ),
        ],
    ),
    (
        IFACE_COMMAND_LIST,
        &[
            IID_DEVICE_CHILD,
            iid(
                0xA24B_C4D1,
                0x769E,
                0x43F7,
                [0x80, 0x13, 0x98, 0xFF, 0x56, 0x6C, 0x18, 0xE2],
            ),
        ],
    ),
    (
        IFACE_CLASS_LINKAGE,
        &[
            IID_DEVICE_CHILD,
            iid(
                0xDDF5_7CBA,
                0x9543,
                0x46E4,
                [0xA1, 0x2B, 0xF2, 0x07, 0xA0, 0xFE, 0x7F, 0xED],
            ),
        ],
    ),
    (
        IFACE_QUERY,
        &[
            IID_DEVICE_CHILD,
            IID_ASYNCHRONOUS,
            iid(
                0xD6C0_0747,
                0x87B7,
                0x425E,
                [0xB8, 0x4D, 0x44, 0xD1, 0x08, 0x56, 0x0A, 0xFD],
            ),
        ],
    ),
    (
        IFACE_PREDICATE,
        &[
            IID_DEVICE_CHILD,
            IID_ASYNCHRONOUS,
            IID_QUERY,
            iid(
                0x9EB5_76DD,
                0x9F77,
                0x4D86,
                [0x81, 0xAA, 0x8B, 0xAB, 0x5F, 0xE4, 0x90, 0xE2],
            ),
        ],
    ),
];

/// Whether `iface` answers `iid` as its own interface.
fn answers_own_iid(iface: u16, iid: &[u8; 16]) -> bool {
    OWN_IIDS
        .iter()
        .find(|(entry, _)| *entry == iface)
        .is_some_and(|(_, iids)| iids.contains(iid))
}

/// The vtable size of `iface`, or `None` for an id this module does not own.
pub(crate) fn iface_slots(iface: u16) -> Option<u8> {
    IFACE_SLOTS
        .iter()
        .find(|(entry, _)| *entry == iface)
        .map(|(_, slots)| *slots)
}

/// Allocate a `d3d11.dll` COM object for `iface` and register its first
/// reference.
///
/// `Ok(None)` when the guest heap refused the block, which the caller reports as
/// `E_OUTOFMEMORY`.
pub(crate) fn alloc_object(ctx: &mut HandlerContext<'_>, iface: u16) -> Result<Option<u64>> {
    let Some(slots) = iface_slots(iface) else {
        return Ok(None);
    };
    let object = alloc_ext_com_object(&mut *ctx.engine, ctx.state, iface, slots)?;
    if object == 0 {
        return Ok(None);
    }
    Ok(Some(object))
}

/// Hand an allocated object to the guest through `out`.
pub(crate) fn hand_out(
    ctx: &mut HandlerContext<'_>,
    object: Option<u64>,
    out: u64,
) -> Result<WinApiHandlerResult> {
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let Some(object) = object else {
        return ctx.finish(E_OUTOFMEMORY);
    };
    crate::guest_memory::write_u64(&mut *ctx.engine, out, object)?;
    ctx.finish(S_OK)
}

/// Split `"ID3D11_0100::Slot003"` into `(0x0100, 3)`.
///
/// The name shape is [`crate::fake_va::ext_com_method_name`]'s, so this is the
/// inverse of the encoder rather than a second convention.
pub(crate) fn parse_slot(name: &str) -> Option<(u16, u8)> {
    let (prefix, rest) = name.split_once("::Slot")?;
    let hex = prefix.strip_prefix("ID3D11_")?;
    let iface = u16::from_str_radix(hex, 16).ok()?;
    let slot = rest.parse::<u8>().ok()?;
    Some((iface, slot))
}

/// The interface id of a resource of `kind`.
const fn resource_iface(kind: state::ResourceKind) -> u16 {
    match kind {
        state::ResourceKind::Buffer => IFACE_BUFFER,
        state::ResourceKind::Texture1D => IFACE_TEXTURE_1D,
        state::ResourceKind::Texture2D => IFACE_TEXTURE_2D,
        state::ResourceKind::Texture3D => IFACE_TEXTURE_3D,
    }
}

/// The `IUnknown` and `ID3D11DeviceChild` slots every D3D11 object shares.
///
/// `Ok(None)` means "not one of those slots — the caller's own match decides".
/// The interface id is only used to recognise the one cross-stack query a D3D11
/// guest actually makes: `ID3D11Device::QueryInterface(IID_IDXGIDevice)`.
pub(crate) fn dispatch_child_slots(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
    interface: u16,
) -> Result<Option<WinApiHandlerResult>> {
    let this = ctx.engine.read_rcx()?;
    match slot {
        // 0: QueryInterface(this, riid, ppvObject)
        0 => {
            let riid = ctx.engine.read_rdx()?;
            let ppv = ctx.engine.read_r8()?;
            if ppv == 0 {
                return Ok(Some(ctx.finish(E_POINTER)?));
            }
            let mut iid = [0_u8; 16];
            if riid != 0 {
                crate::guest_memory::read_bytes(&mut *ctx.engine, riid, &mut iid)?;
            }
            // An object answers its own interface id, which is what COM requires
            // and what a guest validates a pointer with.
            if answers_own_iid(interface, &iid) {
                ctx.state.d3d11().add_ref(this);
                crate::guest_memory::write_u64(&mut *ctx.engine, ppv, this)?;
                return Ok(Some(ctx.finish(S_OK)?));
            }
            // A façade is one more interface of its device: `IUnknown` and the
            // device's own ids lead back to the pointer the guest knows it by.
            if matches!(
                interface,
                device::IFACE_DXGI_DEVICE | device::IFACE_VIDEO_DEVICE
            ) && (iid == crate::host_com::IID_IUNKNOWN || answers_own_iid(IFACE_DEVICE, &iid))
            {
                let device = ctx.state.d3d11().device_of(this);
                ctx.state.d3d11().add_ref(device);
                crate::guest_memory::write_u64(&mut *ctx.engine, ppv, device)?;
                return Ok(Some(ctx.finish(S_OK)?));
            }
            // Every object answers `IUnknown`, and a device additionally answers
            // the `IDXGIDevice` ladder with a device-façade object whose
            // `GetAdapter` works. Any other IID is `E_NOINTERFACE`: WIE's tables
            // are keyed by interface id, not by GUID, so claiming to answer an
            // id it cannot name would hand the guest a pointer it cannot call.
            let wants_unknown = riid == 0 || iid == crate::host_com::IID_IUNKNOWN;
            if wants_unknown {
                ctx.state.d3d11().add_ref(this);
                crate::guest_memory::write_u64(&mut *ctx.engine, ppv, this)?;
                return Ok(Some(ctx.finish(S_OK)?));
            }
            // One façade serves the whole `IDXGIDevice` … `…Device4` ladder, so
            // a device hands it out and the façade itself answers the upgrade —
            // ANGLE's renderer gates on `mDevice.As(IDXGIDevice2)`, and a guest
            // that already holds the pointer must be able to reach the same
            // answer without going back to the device.
            if device::is_dxgi_device_iid(&iid) {
                if interface == IFACE_DEVICE {
                    let object = device::create_dxgi_device(ctx, this)?;
                    return Ok(Some(hand_out(ctx, object, ppv)?));
                }
                if interface == device::IFACE_DXGI_DEVICE {
                    ctx.state.d3d11().add_ref(this);
                    crate::guest_memory::write_u64(&mut *ctx.engine, ppv, this)?;
                    return Ok(Some(ctx.finish(S_OK)?));
                }
            }
            // The façade is an `IDXGIObject` — that is the interface its first
            // seven slots belong to — so it has to answer to that name as well.
            if interface == device::IFACE_DXGI_DEVICE && iid == crate::dxgi::IID_IDXGI_OBJECT {
                ctx.state.d3d11().add_ref(this);
                crate::guest_memory::write_u64(&mut *ctx.engine, ppv, this)?;
                return Ok(Some(ctx.finish(S_OK)?));
            }
            // Chromium's DirectComposition support `As`es the device for the
            // `ID3D11VideoDevice` … `…VideoDevice1` ladder on every startup and
            // logs an error when the query fails, so a device hands out a
            // video-device façade and the façade itself answers the upgrade.
            if iid == IID_ID3D11_VIDEO_DEVICE || iid == IID_ID3D11_VIDEO_DEVICE1 {
                if interface == IFACE_DEVICE {
                    let object = device::create_video_device(ctx, this)?;
                    return Ok(Some(hand_out(ctx, object, ppv)?));
                }
                if interface == device::IFACE_VIDEO_DEVICE {
                    ctx.state.d3d11().add_ref(this);
                    crate::guest_memory::write_u64(&mut *ctx.engine, ppv, this)?;
                    return Ok(Some(ctx.finish(S_OK)?));
                }
            }
            // Every resource is an `IDXGIResource` too. Its façade answers those
            // ids itself, and any other one as the resource does.
            if matches!(
                interface,
                IFACE_BUFFER | IFACE_TEXTURE_1D | IFACE_TEXTURE_2D | IFACE_TEXTURE_3D
            ) && device::DXGI_RESOURCE_IIDS.contains(&iid)
            {
                let object = device::create_dxgi_resource(ctx, this)?;
                return Ok(Some(hand_out(ctx, object, ppv)?));
            }
            if interface == device::IFACE_DXGI_RESOURCE {
                let resource = ctx.state.d3d11().device_of(this);
                let kind = ctx
                    .state
                    .d3d11()
                    .resource(resource)
                    .map(|record| resource_iface(record.kind));
                let target = if device::DXGI_RESOURCE_IIDS.contains(&iid) {
                    this
                } else if kind.is_some_and(|kind| answers_own_iid(kind, &iid)) {
                    resource
                } else {
                    0
                };
                if target != 0 {
                    ctx.state.d3d11().add_ref(target);
                    crate::guest_memory::write_u64(&mut *ctx.engine, ppv, target)?;
                    return Ok(Some(ctx.finish(S_OK)?));
                }
            }
            // A swap chain back buffer's texels are the chain's, so the texture
            // is also an `IDXGISurface`: Direct2D takes that surface to draw the
            // frame the same `Present` publishes. A texture that is not a back
            // buffer has no surface to hand out.
            if interface == IFACE_TEXTURE_2D && crate::dxgi::wants_surface_interface(&iid) {
                let backing = ctx
                    .state
                    .d3d11()
                    .resource(this)
                    .and_then(|record| record.swap_chain.as_ref())
                    .map(|backing| (backing.chain, backing.buffer));
                if let Some((chain, buffer)) = backing
                    && let Some(object) =
                        crate::dxgi::create_backbuffer_surface(ctx, chain, buffer)?
                {
                    return Ok(Some(hand_out(ctx, Some(object), ppv)?));
                }
            }
            crate::guest_memory::write_u64(&mut *ctx.engine, ppv, 0)?;
            // A refusal is how a guest discovers the ladder stops here, but it is
            // also the first line of a support bug: name the interface and the
            // IID at `debug` so a run that fails later can be traced back.
            tracing::debug!(
                interface = format_args!("ID3D11_{interface:04X}"),
                iid = format_args!("{:02X?}", iid),
                "QueryInterface refused"
            );
            Ok(Some(ctx.finish(E_NOINTERFACE)?))
        }
        // 1: AddRef
        1 => {
            let refs = ctx.state.d3d11().add_ref(this);
            Ok(Some(ctx.finish(u64::from(refs))?))
        }
        // 2: Release
        2 => {
            let refs = ctx.state.d3d11().release(this);
            for block in ctx.state.d3d11().take_loose_blocks() {
                free_block(ctx, block);
            }
            Ok(Some(ctx.finish(u64::from(refs))?))
        }
        // 3: GetDevice(this, ppDevice)
        3 => {
            let ppv = ctx.engine.read_rdx()?;
            if ppv == 0 {
                return Ok(Some(ctx.finish(E_POINTER)?));
            }
            let device = ctx.state.d3d11().device_of(this);
            // COM: an interface pointer handed out is AddRef'ed; callers
            // Release it, so skipping this would drain the device's count.
            if device != 0 {
                ctx.state.d3d11().add_ref(device);
            }
            crate::guest_memory::write_u64(&mut *ctx.engine, ppv, device)?;
            Ok(Some(ctx.finish(S_OK)?))
        }
        // 4: GetPrivateData — nothing in WIE stores a private-data blob.
        4 => Ok(Some(ctx.finish(DXGI_ERROR_INVALID_CALL)?)),
        // 5: SetPrivateData, 6: SetPrivateDataInterface — accepted and dropped.
        5 | 6 => Ok(Some(ctx.finish(S_OK)?)),
        _ => Ok(None),
    }
}

/// Dispatch a `d3d11.dll` name.
///
/// Handles both shapes a guest reaches this module through: an export name, and
/// an extended-COM vtable slot (whose name `wie-runtime` builds from the stop
/// address, so it never appears in an import table).
pub fn dispatch_d3d11(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    let Some((iface, slot)) = parse_slot(name) else {
        return dispatch_export(ctx, name);
    };
    if !(EXT_COM_D3D11_BASE..=0x01FF).contains(&iface) {
        // Another stack's interface: report "not here" so the runtime names the
        // DLL that owns it instead of dispatching a call to nothing.
        return Ok(None);
    }
    let result = match iface {
        IFACE_DEVICE => device::dispatch_device(ctx, slot)?,
        IFACE_DEVICE_CONTEXT => context::dispatch_context(ctx, slot)?,
        IFACE_COMMAND_LIST => context::dispatch_command_list(ctx, slot)?,
        device::IFACE_VIDEO_DEVICE => device::dispatch_video_device(ctx, slot)?,
        device::IFACE_DXGI_RESOURCE => device::dispatch_dxgi_resource(ctx, slot)?,
        device::IFACE_VIDEO_PROCESSOR_ENUMERATOR => {
            device::dispatch_video_processor_enumerator(ctx, slot)?
        }
        _ if device::IFACE_DXGI_DEVICE == iface => device::dispatch_dxgi_device(ctx, slot)?,
        _ => {
            let Some(result) = dispatch_child_slots(ctx, slot, iface)? else {
                let object = device::dispatch_object(ctx, iface, slot)?;
                return Ok(Some(object));
            };
            result
        }
    };
    Ok(Some(result))
}

crate::soft_dispatch::soft_exports! {
    ("d3d11createdevice", handle_create_device),
    ("d3d11createdeviceandswapchain", handle_create_device_and_swap_chain),
    ("d3d11corecreatedevice", handle_core_create_device),
    ("d3d11corecreatelayereddevice", handle_core_create_layered_device),
    ("d3d11coregetlayereddevicesize", handle_core_get_layered_device_size),
    ("d3d11coreregisterlayers", handle_core_register_layers),
    ("d3d11on12createdevice", handle_d3d11_on_12_create_device),
    ("createdirect3d11devicefromdxgidevice", handle_create_d3d11_device_from_dxgi_device),
    ("createdirect3d11surfacefromdxgisurface", handle_create_d3d11_surface_from_dxgi_surface),
}

/// Read a guest argument by index, checked through the one place that knows the
/// Win64 argument layout.
pub(crate) fn argument(ctx: &mut HandlerContext<'_>, index: usize) -> Result<u64> {
    let register = match index {
        0 => ArgReg::Rcx,
        1 => ArgReg::Rdx,
        2 => ArgReg::R8,
        _ => ArgReg::R9,
    };
    if index < 4 {
        return read_arg(&mut *ctx.engine, register, "d3d11");
    }
    crate::win64_args::arg(&mut *ctx.engine, index)
}

/// Dispatch one of `d3d11.dll`'s exports, or `Ok(None)` for a name this module
/// does not answer.
fn dispatch_export(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    let folded = name.to_ascii_lowercase();
    crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, folded.as_str())
}
