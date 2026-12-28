//! Handles `dxgi.dll` — DirectX Graphics Infrastructure (Tier 1).
//!
//! Pure Rust (zero `unsafe`, zero C dependencies) implementation of the six
//! `dxgi.dll` exports (`CreateDXGIFactory`, `CreateDXGIFactory1`,
//! `CreateDXGIFactory2`, `DXGIDeclareAdapterRemovalSupport`,
//! `DXGIGetDebugInterface`, `DXGIGetDebugInterface1`) and the five COM
//! interfaces a DXGI guest enumerates its way through: `IDXGIFactory`,
//! `IDXGIAdapter`, `IDXGIOutput`, `IDXGISwapChain`, `IDXGISurface`.
//!
//! ## What is real, and what is honest
//!
//! One adapter, backed by the host's Metal device ([`crate::gpu::shared_gpu`]):
//! `GetDesc` … `GetDesc3` report the live device name, the Apple vendor id, and
//! the device's `maxBufferLength` as both the dedicated and the shared pool —
//! Apple silicon has one unified pool, so there is no second number to invent.
//! Its LUID is a constant: one adapter, one identity, which is what makes
//! `IDXGIFactory4::EnumAdapterByLuid` answerable at all.
//!
//! One output, the primary display at `\\.\DISPLAY1`, `0,0,1920,1080`, attached
//! to the desktop, listing three modes (1920×1080, 1280×720, 800×600 @ 60 Hz).
//!
//! A swap chain stores the rectangle, format, buffer count and window it was
//! created with, hands out one `IDXGISurface` per buffer, and counts `Present`
//! calls. It does not present: putting a frame on screen is `crate::present`'s
//! job, and WIE's own renderers draw through D3D9/OpenGL rather than through a
//! DXGI chain. Nothing here claims a frame reached a display.
//!
//! What is deliberately absent, and answers the way the guest can act on:
//! `DXGIGetDebugInterface{1}` → `E_NOINTERFACE` (there is no debug layer to
//! hand out), `IDXGIAdapter::CheckInterfaceSupport` →
//! `DXGI_ERROR_UNSUPPORTED` (no D3D9 UMD behind this adapter),
//! `EnumWarpAdapter` → `DXGI_ERROR_NOT_FOUND` (WIE does not emulate WARP), and
//! every other unsupported out-pointer answers `E_NOTIMPL`.

use anyhow::Result;
use foldhash::HashMap;
use wie_cpu::CpuEngine;

use crate::WinApiState;
use crate::fake_va::HostComIface;
use crate::gpu::{RenderTarget, shared_gpu};
use crate::guest_memory::{
    read_bytes, read_u32, read_u64, write_bytes, write_i32, write_u32, write_u64,
};
use crate::guest_string::write_utf16_c_string;
use crate::host_com::{IID_IUNKNOWN, alloc_host_com_object, parse_com_slot};
use crate::kernel32::low_u32;
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

const S_OK: u64 = 0;
const E_NOTIMPL: u64 = 0x8000_4001;
const E_NOINTERFACE: u64 = 0x8000_4002;
const E_POINTER: u64 = 0x8000_4003;
const E_OUTOFMEMORY: u64 = 0x8007_000E;
const E_INVALIDARG: u64 = 0x8007_0057;
/// `DXGI_ERROR_INVALID_CALL` — the shape of the call cannot be served.
const DXGI_ERROR_INVALID_CALL: u64 = 0x887A_0001;
/// `DXGI_ERROR_NOT_FOUND` — the enumeration index is past the last object.
const DXGI_ERROR_NOT_FOUND: u64 = 0x887A_0002;
/// `DXGI_ERROR_UNSUPPORTED` — no driver for the interface being asked for.
const DXGI_ERROR_UNSUPPORTED: u64 = 0x887A_0004;

// ── Interface identities ───────────────────────────────────────────────────

/// `IID_IDXGIObject` = `{AEC22FB8-76F3-4639-9BE0-28EB43A67A2E}`.
pub(crate) const IID_IDXGI_OBJECT: [u8; 16] = [
    0xB8, 0x2F, 0xC2, 0xAE, 0xF3, 0x76, 0x39, 0x46, 0x9B, 0xE0, 0x28, 0xEB, 0x43, 0xA6, 0x7A, 0x2E,
];

/// `IID_IDXGIDevice` = `{54EC77FA-1377-44E6-8C32-88FD5F44C84C}`.
///
/// The device façade's own name, and the interface `CheckInterfaceSupport` is
/// asked about when a guest wants the UMD version the modern way.
pub(crate) const IID_IDXGI_DEVICE: [u8; 16] = [
    0xFA, 0x77, 0xEC, 0x54, 0x77, 0x13, 0xE6, 0x44, 0x8C, 0x32, 0x88, 0xFD, 0x5F, 0x44, 0xC8, 0x4C,
];

/// `IID_IDXGIDeviceSubObject` = `{3D3E0379-F9DE-4D58-BB6C-18D62992F1A6}`.
const IID_IDXGI_DEVICE_SUB_OBJECT: [u8; 16] = [
    0x79, 0x03, 0x3E, 0x3D, 0xDE, 0xF9, 0x58, 0x4D, 0xBB, 0x6C, 0x18, 0xD6, 0x29, 0x92, 0xF1, 0xA6,
];

/// `IID_IDXGIFactory` = `{7B7166EC-21C7-44AE-B21A-C9AE321AE369}`.
const IID_IDXGI_FACTORY: [u8; 16] = [
    0xEC, 0x66, 0x71, 0x7B, 0xC7, 0x21, 0xAE, 0x44, 0xB2, 0x1A, 0xC9, 0xAE, 0x32, 0x1A, 0xE3, 0x69,
];

/// `IID_IDXGIFactory1` = `{770AAE78-F26F-4DBA-A829-253C83D1B387}`.
const IID_IDXGI_FACTORY1: [u8; 16] = [
    0x78, 0xAE, 0x0A, 0x77, 0x6F, 0xF2, 0xBA, 0x4D, 0xA8, 0x29, 0x25, 0x3C, 0x83, 0xD1, 0xB3, 0x87,
];

/// `IID_IDXGIFactory2` = `{50C83A1C-E072-4C48-87B0-3630FA36A6D0}`.
const IID_IDXGI_FACTORY2: [u8; 16] = [
    0x1C, 0x3A, 0xC8, 0x50, 0x72, 0xE0, 0x48, 0x4C, 0x87, 0xB0, 0x36, 0x30, 0xFA, 0x36, 0xA6, 0xD0,
];

/// `IID_IDXGIFactory3` = `{25483823-CD46-4C7D-86CA-47AA95B837BD}`.
const IID_IDXGI_FACTORY3: [u8; 16] = [
    0x23, 0x38, 0x48, 0x25, 0x46, 0xCD, 0x7D, 0x4C, 0x86, 0xCA, 0x47, 0xAA, 0x95, 0xB8, 0x37, 0xBD,
];

/// `IID_IDXGIFactory4` = `{1BC6EA02-EF36-464F-BF0C-21CAA79CB211}`.
const IID_IDXGI_FACTORY4: [u8; 16] = [
    0x02, 0xEA, 0xC6, 0x1B, 0x36, 0xEF, 0x4F, 0x46, 0xBF, 0x0C, 0x21, 0xCA, 0xA7, 0x9C, 0xB2, 0x11,
];

/// `IID_IDXGIFactory5` = `{7632E1F5-EE65-4DCA-87FD-84CD75F8838D}`.
const IID_IDXGI_FACTORY5: [u8; 16] = [
    0xF5, 0xE1, 0x32, 0x76, 0x65, 0xEE, 0xCA, 0x4D, 0x87, 0xFD, 0x84, 0xCD, 0x75, 0xF8, 0x83, 0x8D,
];

/// `IID_IDXGIFactory6` = `{C1B6694F-FF09-44A9-B03C-77900A0A1D17}`.
const IID_IDXGI_FACTORY6: [u8; 16] = [
    0x4F, 0x69, 0xB6, 0xC1, 0x09, 0xFF, 0xA9, 0x44, 0xB0, 0x3C, 0x77, 0x90, 0x0A, 0x0A, 0x1D, 0x17,
];

/// `IID_IDXGIFactory7` = `{A4966EED-76DB-44DA-84C1-EE9A7AFB20A8}`.
const IID_IDXGI_FACTORY7: [u8; 16] = [
    0xED, 0x6E, 0x96, 0xA4, 0xDB, 0x76, 0xDA, 0x44, 0x84, 0xC1, 0xEE, 0x9A, 0x7A, 0xFB, 0x20, 0xA8,
];

/// `IID_IDXGIAdapter` = `{2411E7E1-12AC-4CCF-BD14-9798E8534DC0}`.
const IID_IDXGI_ADAPTER: [u8; 16] = [
    0xE1, 0xE7, 0x11, 0x24, 0xAC, 0x12, 0xCF, 0x4C, 0xBD, 0x14, 0x97, 0x98, 0xE8, 0x53, 0x4D, 0xC0,
];

/// `IID_IDXGIAdapter1` = `{29038F61-3839-4626-91FD-086879011A05}`.
const IID_IDXGI_ADAPTER1: [u8; 16] = [
    0x61, 0x8F, 0x03, 0x29, 0x39, 0x38, 0x26, 0x46, 0x91, 0xFD, 0x08, 0x68, 0x79, 0x01, 0x1A, 0x05,
];

/// `IID_IDXGIAdapter2` = `{0AA1AE0A-FA0E-4B84-8EF4-E5555B019B8C}`.
const IID_IDXGI_ADAPTER2: [u8; 16] = [
    0x0A, 0xAE, 0xA1, 0x0A, 0x0E, 0xFA, 0x84, 0x4B, 0x8E, 0xF4, 0xE5, 0x55, 0x5B, 0x01, 0x9B, 0x8C,
];

/// `IID_IDXGIAdapter3` = `{6007896C-3244-4AFD-BF18-A6D3BEDA5023}`.
const IID_IDXGI_ADAPTER3: [u8; 16] = [
    0x6C, 0x89, 0x07, 0x60, 0x44, 0x32, 0xFD, 0x4A, 0xBF, 0x18, 0xA6, 0xD3, 0xBE, 0xDA, 0x50, 0x23,
];

/// `IID_IDXGIAdapter4` = `{3C8D99D1-4FBF-4181-A82C-AF66BF7BD24E}`.
const IID_IDXGI_ADAPTER4: [u8; 16] = [
    0xD1, 0x99, 0x8D, 0x3C, 0xBF, 0x4F, 0x81, 0x41, 0xA8, 0x2C, 0xAF, 0x66, 0xBF, 0x7B, 0xD2, 0x4E,
];

/// `IID_IDXGIOutput` = `{AE02EEDB-C735-4690-8D52-5A8DC20213AA}`.
const IID_IDXGI_OUTPUT: [u8; 16] = [
    0xDB, 0xEE, 0x02, 0xAE, 0x35, 0xC7, 0x90, 0x46, 0x8D, 0x52, 0x5A, 0x8D, 0xC2, 0x02, 0x13, 0xAA,
];

/// `IID_IDXGIOutput1` = `{00CDDEA8-939B-4B83-A340-A685226666CC}`.
const IID_IDXGI_OUTPUT1: [u8; 16] = [
    0xA8, 0xDE, 0xCD, 0x00, 0x9B, 0x93, 0x83, 0x4B, 0xA3, 0x40, 0xA6, 0x85, 0x22, 0x66, 0x66, 0xCC,
];

/// `IID_IDXGISwapChain` = `{310D36A0-D2E7-4C0A-AA04-6A9D23B8886A}`.
const IID_IDXGI_SWAP_CHAIN: [u8; 16] = [
    0xA0, 0x36, 0x0D, 0x31, 0xE7, 0xD2, 0x0A, 0x4C, 0xAA, 0x04, 0x6A, 0x9D, 0x23, 0xB8, 0x88, 0x6A,
];

/// `IID_IDXGISwapChain1` = `{790A45F7-0D07-4876-83A0-0A55CFE6F4AA}`.
const IID_IDXGI_SWAP_CHAIN1: [u8; 16] = [
    0xF7, 0x45, 0x0A, 0x79, 0x07, 0x0D, 0x76, 0x48, 0x83, 0xA0, 0x0A, 0x55, 0xCF, 0xE6, 0xF4, 0xAA,
];

/// `IID_IDXGISwapChain2` = `{A8BE2AC4-199F-4946-B331-79599FB98DE7}`.
const IID_IDXGI_SWAP_CHAIN2: [u8; 16] = [
    0xC4, 0x2A, 0xBE, 0xA8, 0x9F, 0x19, 0x46, 0x49, 0xB3, 0x31, 0x79, 0x59, 0x9F, 0xB9, 0x8D, 0xE7,
];

/// `IID_IDXGISwapChain3` = `{94D99BDB-F1F8-4AB0-B236-7DA0170EDAB1}`.
const IID_IDXGI_SWAP_CHAIN3: [u8; 16] = [
    0xDB, 0x9B, 0xD9, 0x94, 0xF8, 0xF1, 0xB0, 0x4A, 0xB2, 0x36, 0x7D, 0xA0, 0x17, 0x0E, 0xDA, 0xB1,
];

/// `IID_IDXGISurface` = `{CAFCB56C-6AC3-4889-BF47-9E23BBD260EC}`.
const IID_IDXGI_SURFACE: [u8; 16] = [
    0x6C, 0xB5, 0xFC, 0xCA, 0xC3, 0x6A, 0x89, 0x48, 0xBF, 0x47, 0x9E, 0x23, 0xBB, 0xD2, 0x60, 0xEC,
];

/// `IID_IDXGISurface1` = `{4AE63092-6327-4C1B-812E-BF3D2EAF1E49}`.
const IID_IDXGI_SURFACE1: [u8; 16] = [
    0x92, 0x30, 0xE6, 0x4A, 0x27, 0x63, 0x1B, 0x4C, 0x81, 0x2E, 0xBF, 0x3D, 0x2E, 0xAF, 0x1E, 0x49,
];

/// Every IID `IDXGIFactory` … `IDXGIFactory7` answers to.
///
/// WIE hands out one COM object per factory, so the whole version ladder is the
/// same pointer: `QueryInterface` for any member succeeds rather than making the
/// guest fall back to guessing what the object supports.
const FACTORY_IIDS: &[[u8; 16]] = &[
    IID_IDXGI_OBJECT,
    IID_IDXGI_FACTORY,
    IID_IDXGI_FACTORY1,
    IID_IDXGI_FACTORY2,
    IID_IDXGI_FACTORY3,
    IID_IDXGI_FACTORY4,
    IID_IDXGI_FACTORY5,
    IID_IDXGI_FACTORY6,
    IID_IDXGI_FACTORY7,
];

/// Every IID `IDXGIAdapter` … `IDXGIAdapter4` answers to.
const ADAPTER_IIDS: &[[u8; 16]] = &[
    IID_IDXGI_OBJECT,
    IID_IDXGI_ADAPTER,
    IID_IDXGI_ADAPTER1,
    IID_IDXGI_ADAPTER2,
    IID_IDXGI_ADAPTER3,
    IID_IDXGI_ADAPTER4,
];

/// Every IID `IDXGIOutput` / `IDXGIOutput1` answers to.
const OUTPUT_IIDS: &[[u8; 16]] = &[IID_IDXGI_OBJECT, IID_IDXGI_OUTPUT, IID_IDXGI_OUTPUT1];

/// Every IID `IDXGISwapChain` … `IDXGISwapChain3` answers to.
const SWAP_CHAIN_IIDS: &[[u8; 16]] = &[
    IID_IDXGI_OBJECT,
    IID_IDXGI_DEVICE_SUB_OBJECT,
    IID_IDXGI_SWAP_CHAIN,
    IID_IDXGI_SWAP_CHAIN1,
    IID_IDXGI_SWAP_CHAIN2,
    IID_IDXGI_SWAP_CHAIN3,
];

/// Every IID `IDXGISurface` / `IDXGISurface1` answers to.
const SURFACE_IIDS: &[[u8; 16]] = &[
    IID_IDXGI_OBJECT,
    IID_IDXGI_DEVICE_SUB_OBJECT,
    IID_IDXGI_SURFACE,
    IID_IDXGI_SURFACE1,
];

// ── Vtable sizes ───────────────────────────────────────────────────────────
//
// One object per family covers the family's whole version ladder, so the vtable
// is as long as the newest interface in it. A shorter table would let a guest
// that `QueryInterface`d `IDXGIFactory7` call a slot the object never allocated.

/// `IUnknown` (3) + `IDXGIObject` (4) + `IDXGIFactory` … `IDXGIFactory7`.
const FACTORY_SLOTS: usize = 32;
/// `IUnknown` (3) + `IDXGIObject` (4) + `IDXGIAdapter` … `IDXGIAdapter4`.
const ADAPTER_SLOTS: usize = 19;
/// `IUnknown` (3) + `IDXGIObject` (4) + `IDXGIOutput` + `IDXGIOutput1`.
const OUTPUT_SLOTS: usize = 23;
/// `IUnknown` (3) + `IDXGIObject` (4) + `GetDevice` + `IDXGISwapChain` +
/// `IDXGISwapChain1` … `IDXGISwapChain3`: through `ResizeBuffers1`.
const SWAP_CHAIN_SLOTS: usize = 40;
/// `IUnknown` (3) + `IDXGIObject` (4) + `GetDevice` + `IDXGISurface` +
/// `IDXGISurface1`: through `ReleaseDC`.
const SURFACE_SLOTS: usize = 13;

// ── Adapter identity ───────────────────────────────────────────────────────

/// Apple's PCI vendor id: the adapter is the host's Apple GPU.
const APPLE_VENDOR_ID: u32 = 0x106B;
/// Device id 1 — WIE reports one synthetic Apple GPU, not a PCI part number.
const APPLE_DEVICE_ID: u32 = 0x0001;
/// Reported revision, so a guest that prints it has something non-zero.
const APPLE_REVISION: u32 = 1;
/// `DXGI_ADAPTER_FLAG_NONE`: WIE's adapter is real hardware, not a software
/// fallback, so no `DXGI_ADAPTER_FLAG_SOFTWARE` bit.
const ADAPTER_FLAG_NONE: u32 = 0;
/// Constant adapter LUID (low part) — one adapter, one identity, and it is what
/// `IDXGIFactory4::EnumAdapterByLuid` matches against.
const ADAPTER_LUID_LOW: u32 = 0x0001_0001;
/// Constant adapter LUID (high part).
const ADAPTER_LUID_HIGH: i32 = 0;
/// `DXGI_GRAPHICS_PREEMPTION_DMA_BUFFER_BOUNDARY` and its compute twin: the
/// coarsest granularity, which is the honest answer for a Metal device with no
/// WDDM preemption model. Guests read these to size their own budgets.
const PREEMPTION_DMA_BUFFER_BOUNDARY: u32 = 0;
/// Adapter name when the host has no Metal device to describe.
const FALLBACK_ADAPTER_NAME: &str = "WIE Apple Silicon Metal Adapter";
/// Memory pool reported when the host has no Metal device.
const FALLBACK_MEMORY_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// `DXGI_ADAPTER_DESC::Description` is a `WCHAR[128]` at offset 0.
const ADAPTER_DESC_NAME_UNITS: usize = 128;
const ADAPTER_DESC_VENDOR_ID: u64 = 256;
const ADAPTER_DESC_DEVICE_ID: u64 = 260;
const ADAPTER_DESC_SUBSYS_ID: u64 = 264;
const ADAPTER_DESC_REVISION: u64 = 268;
const ADAPTER_DESC_DEDICATED_VIDEO_MEMORY: u64 = 272;
const ADAPTER_DESC_DEDICATED_SYSTEM_MEMORY: u64 = 280;
const ADAPTER_DESC_SHARED_SYSTEM_MEMORY: u64 = 288;
/// `LUID AdapterLuid` — `LowPart` here, `HighPart` four bytes on.
const ADAPTER_DESC_LUID: u64 = 296;
/// `UINT Flags` — present from `DXGI_ADAPTER_DESC1` up.
const ADAPTER_DESC_FLAGS: u64 = 304;
/// `DXGI_GRAPHICS_PREEMPTION_GRANULARITY` — from `DXGI_ADAPTER_DESC2` up.
const ADAPTER_DESC_GRAPHICS_PREEMPTION: u64 = 308;
/// `DXGI_COMPUTE_PREEMPTION_GRANULARITY` — from `DXGI_ADAPTER_DESC2` up.
const ADAPTER_DESC_COMPUTE_PREEMPTION: u64 = 312;

// ── Output identity and modes ──────────────────────────────────────────────

/// The primary display's GDI device name, as `IDXGIOutput::GetDesc` reports it.
const OUTPUT_DEVICE_NAME: &str = r"\\.\DISPLAY1";
/// `DXGI_OUTPUT_DESC::DeviceName` is a `WCHAR[32]` at offset 0.
const OUTPUT_DESC_DEVICE_NAME_UNITS: usize = 32;
const OUTPUT_DESC_RECT: u64 = 64;
const OUTPUT_DESC_ATTACHED_TO_DESKTOP: u64 = 80;
const OUTPUT_DESC_ROTATION: u64 = 84;
const OUTPUT_DESC_MONITOR: u64 = 88;
/// The desktop rectangle every mode in the list fits inside.
const DESKTOP_WIDTH: u32 = 1920;
const DESKTOP_HEIGHT: u32 = 1080;
/// `DXGI_MODE_ROTATION_IDENTITY`.
const ROTATION_IDENTITY: u32 = 1;

/// The `(width, height)` pairs `GetDisplayModeList` reports, widest first — the
/// order a real driver lists them in, with the desktop resolution leading.
pub(crate) const DISPLAY_MODE_DIMENSIONS: [(u32, u32); 3] =
    [(DESKTOP_WIDTH, DESKTOP_HEIGHT), (1280, 720), (800, 600)];
/// Every listed mode is 60 Hz: `DXGI_RATIONAL { Numerator, Denominator }`.
const MODE_REFRESH_NUMERATOR: u32 = 60;
const MODE_REFRESH_DENOMINATOR: u32 = 1;
/// `DXGI_MODE_SCANLINE_ORDER_UNSPECIFIED`.
const MODE_SCANLINE_ORDER_UNSPECIFIED: u32 = 0;
/// `DXGI_MODE_SCALING_UNSPECIFIED`.
const MODE_SCALING_UNSPECIFIED: u32 = 0;
/// `DXGI_MODE_DESC` = `UINT Width, UINT Height, DXGI_RATIONAL (8), DXGI_FORMAT,
/// DXGI_MODE_SCANLINE_ORDER, DXGI_MODE_SCALING` = 28 bytes.
const MODE_DESC_SIZE: u64 = 28;
/// `DXGI_MODE_DESC1` = the same plus `BOOL Stereo` = 32 bytes.
const MODE_DESC1_SIZE: u64 = 32;
/// Offsets inside either mode struct.
const MODE_WIDTH: u64 = 0;
const MODE_HEIGHT: u64 = 4;
const MODE_REFRESH_NUMERATOR_OFFSET: u64 = 8;
const MODE_REFRESH_DENOMINATOR_OFFSET: u64 = 12;
const MODE_FORMAT: u64 = 16;
/// `DXGI_MODE_SCANLINE_ORDER` / `DXGI_MODE_SCALING` trail the format.
const MODE_SCANLINE_ORDER: u64 = 20;
const MODE_SCALING: u64 = 24;

// ── Formats and swap-chain shape ───────────────────────────────────────────

/// `DXGI_FORMAT_UNKNOWN` — the guest asked for "whatever you support".
const FORMAT_UNKNOWN: u32 = 0;
/// `DXGI_FORMAT_R8G8B8A8_UNORM` — the one format WIE's render path produces.
pub(crate) const FORMAT_R8G8B8A8_UNORM: u32 = 28;
/// Every format this module hands out is 32 bpp.
const BYTES_PER_PIXEL: u32 = 4;
/// `DXGI_USAGE_RENDER_TARGET_OUTPUT`.
const DXGI_USAGE_RENDER_TARGET_OUTPUT: u32 = 0x0000_0020;
/// `DXGI_SWAP_EFFECT_DISCARD` — the effect every legacy swap chain is built on.
const SWAP_EFFECT_DISCARD: u32 = 0;
/// `DXGI_ALPHA_MODE_PREMULTIPLIED`: the alpha channel shows what is behind.
const ALPHA_MODE_PREMULTIPLIED: u32 = 1;
/// `DXGI_ALPHA_MODE_IGNORE`.
const ALPHA_MODE_IGNORE: u32 = 3;
/// `DXGI_FEATURE_PRESENT_ALLOW_TEARING`.
const FEATURE_PRESENT_ALLOW_TEARING: u32 = 0;
/// `DXGI_CREATE_FACTORY_DEBUG` — the one `CreateDXGIFactory2` flag there is.
const DXGI_CREATE_FACTORY_DEBUG: u32 = 1;

/// `DXGI_SWAP_CHAIN_DESC` (72 bytes on x64) field offsets.
const SWAP_CHAIN_DESC_WIDTH: u64 = 0;
const SWAP_CHAIN_DESC_HEIGHT: u64 = 4;
const SWAP_CHAIN_DESC_REFRESH_NUMERATOR: u64 = 8;
const SWAP_CHAIN_DESC_REFRESH_DENOMINATOR: u64 = 12;
const SWAP_CHAIN_DESC_FORMAT: u64 = 16;
const SWAP_CHAIN_DESC_SCANLINE_ORDER: u64 = 20;
const SWAP_CHAIN_DESC_SCALING: u64 = 24;
const SWAP_CHAIN_DESC_SAMPLE_COUNT: u64 = 28;
const SWAP_CHAIN_DESC_SAMPLE_QUALITY: u64 = 32;
const SWAP_CHAIN_DESC_BUFFER_USAGE: u64 = 36;
const SWAP_CHAIN_DESC_BUFFER_COUNT: u64 = 40;
/// `HWND OutputWindow`, 8-aligned after the 44 bytes of scalars above.
const SWAP_CHAIN_DESC_OUTPUT_WINDOW: u64 = 48;
const SWAP_CHAIN_DESC_WINDOWED: u64 = 56;
const SWAP_CHAIN_DESC_SWAP_EFFECT: u64 = 60;
const SWAP_CHAIN_DESC_FLAGS: u64 = 64;

/// `DXGI_SWAP_CHAIN_DESC1` (48 bytes) field offsets.
const SWAP_CHAIN_DESC1_WIDTH: u64 = 0;
const SWAP_CHAIN_DESC1_HEIGHT: u64 = 4;
const SWAP_CHAIN_DESC1_FORMAT: u64 = 8;
const SWAP_CHAIN_DESC1_STEREO: u64 = 12;
const SWAP_CHAIN_DESC1_SAMPLE_COUNT: u64 = 16;
const SWAP_CHAIN_DESC1_SAMPLE_QUALITY: u64 = 20;
const SWAP_CHAIN_DESC1_BUFFER_USAGE: u64 = 24;
const SWAP_CHAIN_DESC1_BUFFER_COUNT: u64 = 28;
const SWAP_CHAIN_DESC1_SCALING: u64 = 32;
const SWAP_CHAIN_DESC1_SWAP_EFFECT: u64 = 36;
const SWAP_CHAIN_DESC1_ALPHA_MODE: u64 = 40;
const SWAP_CHAIN_DESC1_FLAGS: u64 = 44;

/// `DXGI_SURFACE_DESC` (24 bytes) field offsets.
const SURFACE_DESC_FORMAT: u64 = 0;
const SURFACE_DESC_SAMPLE_COUNT: u64 = 4;
const SURFACE_DESC_SAMPLE_QUALITY: u64 = 8;
const SURFACE_DESC_USAGE: u64 = 12;
const SURFACE_DESC_WIDTH: u64 = 16;
const SURFACE_DESC_HEIGHT: u64 = 20;

/// `DXGI_MAPPED_RECT { INT Pitch; BYTE *pBits; }` — the pointer is 8-aligned
/// after the 4-byte pitch.
const MAPPED_RECT_PITCH: u64 = 0;
const MAPPED_RECT_BITS: u64 = 8;

/// Cap on the guest block `Map` allocates: an 8 MiB 1080p backbuffer fits, and a
/// bogus guest `width`/`height` is refused rather than turned into a host
/// allocation.
const MAX_SURFACE_BYTES: u64 = 16 * 1024 * 1024;

/// Zero page used to scrub a recycled guest block a surface is mapped onto.
const ZEROS: [u8; 4096] = [0u8; 4096];

/// `DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709`, the one a frame is shown in.
const COLOR_SPACE_SRGB: u32 = 0;

/// One live `IDXGISwapChain` guest COM object.
#[derive(Debug, Clone, Copy)]
pub struct SwapChainRecord {
    /// Backbuffer width in pixels.
    pub width: u32,
    /// Backbuffer height in pixels.
    pub height: u32,
    /// `DXGI_FORMAT` shared by every backbuffer.
    pub format: u32,
    /// How many backbuffers `GetBuffer` will hand out.
    pub buffer_count: u32,
    /// `HWND` the chain presents into; 0 for a composition chain until a
    /// DirectComposition target binds it to its window.
    pub hwnd: u64,
    /// The device pointer the guest created the chain with, so `GetDevice` can
    /// hand it back unchanged.
    pub device: u64,
    /// `Windowed` from the creation desc.
    pub windowed: bool,
    /// `AlphaMode` from the creation desc.
    pub alpha_mode: u32,
    /// `SetFullscreenState`'s current answer.
    pub fullscreen: bool,
    /// `Present` / `Present1` calls served since creation.
    pub present_count: u32,
    /// When the last frame that waits for the display leaves it.
    pub shown_until: Option<std::time::Instant>,
}

impl Default for SwapChainRecord {
    fn default() -> Self {
        Self {
            width: DESKTOP_WIDTH,
            height: DESKTOP_HEIGHT,
            format: FORMAT_R8G8B8A8_UNORM,
            buffer_count: 2,
            hwnd: 0,
            device: 0,
            windowed: true,
            alpha_mode: ALPHA_MODE_IGNORE,
            fullscreen: false,
            present_count: 0,
            shown_until: None,
        }
    }
}

/// One live `IDXGISurface` guest COM object.
#[derive(Debug, Clone, Copy, Default)]
pub struct SurfaceRecord {
    /// Surface width in pixels.
    pub width: u32,
    /// Surface height in pixels.
    pub height: u32,
    /// `DXGI_FORMAT` of the pixels.
    pub format: u32,
    /// Guest VA of the coherent block `Map` allocated; 0 until the first map.
    pub bits: u64,
    /// The swap chain this surface is a back buffer of, or 0 for a surface that
    /// never came from one. A Direct2D target created over the surface presents
    /// its frame through this chain.
    pub chain: u64,
    /// Which of the chain's back buffers this is — the rotation slot that holds
    /// the frame a `Present` after a draw into this buffer publishes.
    pub buffer: u32,
}

impl SurfaceRecord {
    /// Row stride in bytes: every surface format here is 32 bpp.
    fn pitch(&self) -> u32 {
        self.width.saturating_mul(BYTES_PER_PIXEL)
    }

    /// Bytes `Map` must allocate for the whole surface.
    fn buffer_bytes(&self) -> u64 {
        u64::from(self.pitch()).saturating_mul(u64::from(self.height))
    }
}

/// COM object tables for `dxgi.dll`.
#[derive(Debug, Default)]
pub struct DxgiState {
    refcounts: HashMap<u64, u32>,
    swap_chains: HashMap<u64, SwapChainRecord>,
    /// The offscreen render target each swap chain presents from.
    ///
    /// A chain owns one [`crate::gpu::RenderTarget`] created the first time a
    /// guest asks for a buffer (or presents), at the chain's own size; a resize
    /// replaces it. `None` on a host with no Metal device, which is what makes
    /// `Present` fall back to counting frames without publishing one.
    swap_chain_targets: HashMap<u64, std::sync::Arc<RenderTarget>>,
    surfaces: HashMap<u64, SurfaceRecord>,
    /// `MakeWindowAssociation`'s `HWND`, reported back by `GetWindowAssociation`.
    window_association: u64,
    /// `MakeWindowAssociation`'s flag bits, kept so a guest can be told what it
    /// asked for rather than what WIE would have preferred.
    window_association_flags: u32,
}

impl DxgiState {
    /// The device pointer `chain` was created with, or `0`.
    pub(crate) fn creator_of(&self, chain: u64) -> u64 {
        self.swap_chains
            .get(&chain)
            .map_or(0, |record| record.device)
    }

    /// Point a composition swap chain at the window its composition target
    /// shows in.
    ///
    /// `CreateSwapChainForComposition` records no `HWND`; on Windows the chain
    /// reaches a window only through a DirectComposition tree, so the binding
    /// is made when a visual whose content is the chain sits under a target's
    /// root. Returns whether `object` is a live swap chain, which is how the
    /// compositor tells chain content from surface content.
    pub(crate) fn bind_swap_chain_hwnd(&mut self, object: u64, hwnd: u64) -> bool {
        match self.swap_chains.get_mut(&object) {
            Some(record) => std::mem::replace(&mut record.hwnd, hwnd) != hwnd,
            None => false,
        }
    }

    /// Drop the chain behind a DirectComposition surface that is gone.
    pub(crate) fn forget_composition_surface(&mut self, surface: u64) {
        self.swap_chains.remove(&surface);
        self.swap_chain_targets.remove(&surface);
    }

    fn add_ref(&mut self, object: u64) -> u32 {
        let refcount = self.refcounts.entry(object).or_insert(1);
        *refcount = refcount.saturating_add(1);
        *refcount
    }

    fn release(&mut self, object: u64) -> u32 {
        let Some(refcount) = self.refcounts.get_mut(&object) else {
            return 0;
        };
        *refcount = refcount.saturating_sub(1);
        let left = *refcount;
        if left == 0 {
            self.refcounts.remove(&object);
            // A released chain or surface takes its record with it: the guest
            // can no longer reach the object, so its rectangle and its mapped
            // block are dead weight.
            self.swap_chains.remove(&object);
            self.swap_chain_targets.remove(&object);
            self.surfaces.remove(&object);
        }
        left
    }

    /// The `IDXGISurface` record for `object`, if it is one.
    pub(crate) fn surface(&self, object: u64) -> Option<SurfaceRecord> {
        self.surfaces.get(&object).copied()
    }

    /// Record a surface directly. Only the fixtures use this: a guest reaches a
    /// surface through `GetBuffer` or a texture's `QueryInterface`.
    #[cfg(test)]
    pub(crate) fn insert_surface(&mut self, object: u64, record: SurfaceRecord) {
        self.surfaces.insert(object, record);
    }
}

crate::soft_dispatch::soft_exports! {
    ("createdxgifactory", handle_create_dxgi_factory),
    ("createdxgifactory1", handle_create_dxgi_factory1),
    ("createdxgifactory2", handle_create_dxgi_factory2),
    ("dxgideclareadapterremovalsupport", handle_declare_adapter_removal_support),
    ("dxgigetdebuginterface", handle_get_debug_interface),
    ("dxgigetdebuginterface1", handle_get_debug_interface1),
}

/// Dispatch a `DXGI.dll` export or COM vtable slot.
pub fn dispatch_dxgi(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    if let Some((prefix, slot)) = parse_com_slot(name) {
        let result = match prefix {
            "IDXGIFactory" => dispatch_factory(ctx, slot)?,
            "IDXGIAdapter" => dispatch_adapter(ctx, slot)?,
            "IDXGIOutput" => dispatch_output(ctx, slot)?,
            "IDXGISwapChain" => dispatch_swap_chain(ctx, slot)?,
            "IDXGISurface" => dispatch_surface(ctx, slot)?,
            _ => return Ok(None),
        };
        return Ok(Some(result));
    }
    crate::soft_dispatch::dispatch_soft_table(ctx, DISPATCH, name)
}

// ── Shared COM plumbing ────────────────────────────────────────────────────

/// Read the 16-byte `REFIID` / `REFGUID` a guest passes in an argument.
fn read_iid(ctx: &mut HandlerContext<'_>, address: u64) -> Result<[u8; 16]> {
    let mut iid = [0_u8; 16];
    read_bytes(&mut *ctx.engine, address, &mut iid)?;
    Ok(iid)
}

/// Whether `iid` names an interface in `family` (or plain `IUnknown`, which every
/// COM object answers).
fn iid_accepted(family: &[[u8; 16]], iid: &[u8; 16]) -> bool {
    *iid == IID_IUNKNOWN || family.contains(iid)
}

/// Whether `iid` names `IDXGISurface` or `IDXGISurface1` — the query a swap
/// chain back buffer's `ID3D11Texture2D` answers with a surface over the same
/// buffer, which is how a Direct2D target reaches a D3D11 frame.
pub(crate) fn wants_surface_interface(iid: &[u8; 16]) -> bool {
    *iid == IID_IDXGI_SURFACE || *iid == IID_IDXGI_SURFACE1
}

/// Allocate a host COM object for `iface` and referee it, or `None` when the
/// guest heap is exhausted.
fn alloc_object(
    ctx: &mut HandlerContext<'_>,
    iface: HostComIface,
    slots: usize,
) -> Result<Option<u64>> {
    let object = alloc_host_com_object(&mut *ctx.engine, ctx.state, iface, slots)?;
    if object != 0 {
        ctx.state.dxgi().refcounts.insert(object, 1);
        return Ok(Some(object));
    }
    Ok(None)
}

/// Hand an allocated object to the guest through `out`: `E_POINTER` for a null
/// out-pointer, `E_OUTOFMEMORY` when the heap refused the object.
fn hand_out_object(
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
    write_u64(&mut *ctx.engine, out, object)?;
    ctx.finish(S_OK)
}

/// The three `IUnknown` slots, shared by every DXGI object.
///
/// `family` is the version ladder the object answers to: WIE hands out one COM
/// object per family, so a `QueryInterface` for any member succeeds and answers
/// the same pointer instead of making the guest fall back.
fn handle_dxgi_iunknown(
    ctx: &mut HandlerContext<'_>,
    this: u64,
    slot: u8,
    family: &[[u8; 16]],
) -> Result<Option<WinApiHandlerResult>> {
    let result = match slot {
        // 0: QueryInterface(this, riid, ppvObject)
        0 => {
            let riid = ctx.engine.read_rdx()?;
            let ppv = ctx.engine.read_r8()?;
            if ppv == 0 {
                return Ok(Some(ctx.finish(E_POINTER)?));
            }
            let accepted = if riid == 0 {
                // A null `riid` is a guest bug; answering with `IUnknown` keeps
                // the object usable instead of failing an otherwise fine call.
                true
            } else {
                iid_accepted(family, &read_iid(ctx, riid)?)
            };
            if accepted {
                ctx.state.dxgi().add_ref(this);
                write_u64(&mut *ctx.engine, ppv, this)?;
                ctx.finish(S_OK)?
            } else {
                write_u64(&mut *ctx.engine, ppv, 0)?;
                ctx.finish(E_NOINTERFACE)?
            }
        }
        // 1: AddRef
        1 => {
            let refcount = ctx.state.dxgi().add_ref(this);
            ctx.finish(u64::from(refcount))?
        }
        // 2: Release
        2 => {
            let refcount = ctx.state.dxgi().release(this);
            ctx.finish(u64::from(refcount))?
        }
        _ => return Ok(None),
    };
    Ok(Some(result))
}

/// What `IDXGIObject::GetParent` answers for one DXGI object.
///
/// An adapter's parent is the factory that enumerated it — ANGLE's renderer
/// reads it back with `mDxgiAdapter->GetParent(IID_PPV_ARGS(&mDxgiFactory))` and
/// refuses `eglInitialize` with "Could not create DXGI factory" when that fails
/// — and an output's parent is the adapter it hangs off. The other two are named
/// for what they are rather than folded into one answer: a factory really is
/// DXGI's root, while a swap chain's parent (the `IDXGIDevice` that created it)
/// is a device object this module does not build.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ParentKind {
    /// No parent: a factory is DXGI's root.
    Root,
    /// The factory that enumerated the object.
    Factory,
    /// The adapter the object belongs to.
    Adapter,
    /// A parent WIE cannot name (a chain's or a surface's device).
    Unnamed,
}

/// `IDXGIObject::GetParent(this, riid, ppParent)`.
fn parent_object(ctx: &mut HandlerContext<'_>, kind: ParentKind) -> Result<WinApiHandlerResult> {
    let ppv = ctx.engine.read_r8()?;
    if ppv == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, ppv, 0)?;
    match kind {
        ParentKind::Root | ParentKind::Unnamed => ctx.finish(E_NOINTERFACE),
        ParentKind::Factory => {
            let riid = ctx.engine.read_rdx()?;
            if riid != 0 && !iid_accepted(FACTORY_IIDS, &read_iid(ctx, riid)?) {
                return ctx.finish(E_NOINTERFACE);
            }
            let object = alloc_object(ctx, HostComIface::DxgiFactory, FACTORY_SLOTS)?;
            hand_out_object(ctx, object, ppv)
        }
        ParentKind::Adapter => {
            let riid = ctx.engine.read_rdx()?;
            if riid != 0 && !iid_accepted(ADAPTER_IIDS, &read_iid(ctx, riid)?) {
                return ctx.finish(E_NOINTERFACE);
            }
            let object = alloc_object(ctx, HostComIface::DxgiAdapter, ADAPTER_SLOTS)?;
            hand_out_object(ctx, object, ppv)
        }
    }
}

/// The four `IDXGIObject` slots every DXGI object shares.
///
/// Private data is accepted and dropped — nothing in WIE reads it back, and
/// `GetPrivateData` says so with `DXGI_ERROR_NOT_FOUND` rather than inventing a
/// blob. `parent` says what this object's `GetParent` answers.
fn handle_dxgi_object(
    ctx: &mut HandlerContext<'_>,
    slot: u8,
    parent: ParentKind,
) -> Result<Option<WinApiHandlerResult>> {
    let result = match slot {
        // 3: SetPrivateData, 4: SetPrivateDataInterface
        3 | 4 => ctx.finish(S_OK)?,
        // 5: GetPrivateData(this, Name, pDataSize, pData)
        5 => ctx.finish(DXGI_ERROR_NOT_FOUND)?,
        // 6: GetParent(this, riid, ppParent)
        6 => parent_object(ctx, parent)?,
        _ => return Ok(None),
    };
    Ok(Some(result))
}

// ── Adapter metadata ───────────────────────────────────────────────────────

/// Live Metal adapter metadata behind `IDXGIAdapter::GetDesc*`.
#[derive(Debug, Clone)]
struct AdapterInfo {
    /// `DXGI_ADAPTER_DESC::Description`.
    name: String,
    /// `DedicatedVideoMemory`.
    dedicated_video_memory: u64,
    /// `SharedSystemMemory`.
    shared_system_memory: u64,
}

/// Describe the adapter: the host's Metal device when there is one, sensible
/// numbers when there is not.
///
/// Apple silicon has a single unified memory pool, so `maxBufferLength` is both
/// the dedicated and the shared figure — reporting the pool twice is the honest
/// answer, while splitting it would invent a distinction the hardware lacks.
fn adapter_info() -> AdapterInfo {
    #[cfg(target_os = "macos")]
    if let Some(gpu) = crate::gpu::shared_gpu() {
        let device = gpu.device();
        let memory = device.max_buffer_length();
        return AdapterInfo {
            name: format!("{} (WIE Metal)", device.name()),
            dedicated_video_memory: memory,
            shared_system_memory: memory,
        };
    }
    AdapterInfo {
        name: FALLBACK_ADAPTER_NAME.to_owned(),
        dedicated_video_memory: FALLBACK_MEMORY_BYTES,
        shared_system_memory: FALLBACK_MEMORY_BYTES,
    }
}

/// The `UMDVersion` `CheckInterfaceSupport` reports for a D3D10+ interface.
///
/// A WDDM driver fills this with its own build number, in
/// `major.minor.build.revision` packed as `(major << 48) | (minor << 32) |
/// (build << 16) | revision`. WIE's "driver" is the Metal translation layered
/// under `d3d11.dll`, which is not older than any driver a guest has a workaround
/// for, so the number is a current-generation one: it keeps ANGLE and Chromium
/// off their legacy-driver paths instead of inventing a version they would
/// special-case.
const UMD_VERSION: u64 = (31 << 48) | (0 << 32) | (101 << 16);

/// The interfaces a UMD-version query is answered for: `IDXGIDevice`, plus
/// `ID3D10Device` = `{9B7E4C0F-342C-4106-A19F-4F2704F689F0}` and
/// `ID3D10Device1` = `{9B7E4C8F-342C-4106-A19F-4F2704F689F0}` for the older
/// spelling of the same question.
///
/// `CheckInterfaceSupport` is not a "which interfaces exist" query — it asks
/// whether *this* driver implements the interface the caller names, and these are
/// what every WDDM driver answers: DXGI 1.1 moved the UMD version onto
/// `IDXGIDevice`, which is the form ANGLE uses
/// (`Renderer11::populateRenderer11DeviceCaps`) and the one that refuses
/// `eglInitialize` with "Error querying driver version from DXGI Adapter" when it
/// fails. A D3D9 UMD is *not* in this set: WIE has no D3D9 driver behind the
/// adapter and says so.
const UMD_QUERY_IIDS: &[[u8; 16]] = &[
    IID_IDXGI_DEVICE,
    [
        0x0F, 0x4C, 0x7E, 0x9B, 0x2C, 0x34, 0x06, 0x41, 0xA1, 0x9F, 0x4F, 0x27, 0x04, 0xF6, 0x89,
        0xF0,
    ],
    [
        0x8F, 0x4C, 0x7E, 0x9B, 0x2C, 0x34, 0x06, 0x41, 0xA1, 0x9F, 0x4F, 0x27, 0x04, 0xF6, 0x89,
        0xF0,
    ],
];

/// `IDXGIAdapter::CheckInterfaceSupport(this, InterfaceName, pUMDVersion)`.
///
/// `S_OK` plus the UMD version for the D3D10 device interfaces the adapter's D3D11
/// runtime answers, `DXGI_ERROR_UNSUPPORTED` for everything else — a D3D9 UMD and
/// the video interfaces behind it are not part of WIE's model, and reporting a
/// version for them would claim a driver that does not exist.
fn handle_check_interface_support(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let riid = ctx.engine.read_rdx()?;
    let out = ctx.engine.read_r8()?;
    if out != 0 {
        write_u64(&mut *ctx.engine, out, 0)?;
    }
    if riid == 0 || !iid_accepted(UMD_QUERY_IIDS, &read_iid(ctx, riid)?) {
        return ctx.finish(DXGI_ERROR_UNSUPPORTED);
    }
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, out, UMD_VERSION)?;
    ctx.finish(S_OK)
}

/// Which `DXGI_ADAPTER_DESC` generation a `GetDesc*` slot fills in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AdapterDescKind {
    /// `DXGI_ADAPTER_DESC` — 304 bytes, ends at `AdapterLuid`.
    Plain,
    /// `DXGI_ADAPTER_DESC1` — 308 bytes, plus `Flags`.
    Flags,
    /// `DXGI_ADAPTER_DESC2` / `DXGI_ADAPTER_DESC3` — 316 bytes, plus the two
    /// preemption granularities.
    Preemption,
}

/// Write `info` as a `DXGI_ADAPTER_DESC` generation at `address`.
fn write_adapter_desc_fields(
    engine: &mut dyn CpuEngine,
    address: u64,
    info: &AdapterInfo,
    kind: AdapterDescKind,
) -> Result<()> {
    write_utf16_c_string(engine, address, ADAPTER_DESC_NAME_UNITS, &info.name)?;
    write_u32(engine, address + ADAPTER_DESC_VENDOR_ID, APPLE_VENDOR_ID)?;
    write_u32(engine, address + ADAPTER_DESC_DEVICE_ID, APPLE_DEVICE_ID)?;
    write_u32(engine, address + ADAPTER_DESC_SUBSYS_ID, 0)?;
    write_u32(engine, address + ADAPTER_DESC_REVISION, APPLE_REVISION)?;
    write_u64(
        engine,
        address + ADAPTER_DESC_DEDICATED_VIDEO_MEMORY,
        info.dedicated_video_memory,
    )?;
    write_u64(engine, address + ADAPTER_DESC_DEDICATED_SYSTEM_MEMORY, 0)?;
    write_u64(
        engine,
        address + ADAPTER_DESC_SHARED_SYSTEM_MEMORY,
        info.shared_system_memory,
    )?;
    write_u32(engine, address + ADAPTER_DESC_LUID, ADAPTER_LUID_LOW)?;
    write_u32(
        engine,
        address + ADAPTER_DESC_LUID + 4,
        ADAPTER_LUID_HIGH as u32,
    )?;
    if kind != AdapterDescKind::Plain {
        write_u32(engine, address + ADAPTER_DESC_FLAGS, ADAPTER_FLAG_NONE)?;
    }
    if kind == AdapterDescKind::Preemption {
        write_u32(
            engine,
            address + ADAPTER_DESC_GRAPHICS_PREEMPTION,
            PREEMPTION_DMA_BUFFER_BOUNDARY,
        )?;
        write_u32(
            engine,
            address + ADAPTER_DESC_COMPUTE_PREEMPTION,
            PREEMPTION_DMA_BUFFER_BOUNDARY,
        )?;
    }
    Ok(())
}

/// `GetDesc` / `GetDesc1` / `GetDesc2` / `GetDesc3`.
fn handle_adapter_get_desc(
    ctx: &mut HandlerContext<'_>,
    kind: AdapterDescKind,
) -> Result<WinApiHandlerResult> {
    let out = ctx.engine.read_rdx()?;
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let info = adapter_info();
    write_adapter_desc_fields(&mut *ctx.engine, out, &info, kind)?;
    ctx.finish(S_OK)
}

// ── Display modes ──────────────────────────────────────────────────────────

/// One `DXGI_MODE_DESC` worth of output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DisplayMode {
    width: u32,
    height: u32,
    numerator: u32,
    denominator: u32,
    format: u32,
}

impl DisplayMode {
    /// The listed mode at `(width, height)`, at the fixed 60 Hz refresh.
    const fn new(width: u32, height: u32, format: u32) -> Self {
        Self {
            width,
            height,
            numerator: MODE_REFRESH_NUMERATOR,
            denominator: MODE_REFRESH_DENOMINATOR,
            format,
        }
    }
}

/// The format a mode entry reports: the guest's `EnumFormat`, or the
/// render-target format when it asked for `DXGI_FORMAT_UNKNOWN`.
const fn reported_format(requested: u32) -> u32 {
    if requested == FORMAT_UNKNOWN {
        FORMAT_R8G8B8A8_UNORM
    } else {
        requested
    }
}

/// The mode list `GetDisplayModeList` reports for `format`.
fn display_modes(format: u32) -> [DisplayMode; DISPLAY_MODE_DIMENSIONS.len()] {
    let format = reported_format(format);
    let mut modes = [DisplayMode::new(0, 0, format); DISPLAY_MODE_DIMENSIONS.len()];
    for (slot, (width, height)) in modes.iter_mut().zip(DISPLAY_MODE_DIMENSIONS) {
        *slot = DisplayMode::new(width, height, format);
    }
    modes
}

/// The listed mode closest to a requested width.
fn nearest_mode(width: u32) -> (u32, u32) {
    let mut chosen = DISPLAY_MODE_DIMENSIONS[0];
    let mut best_distance = chosen.0.abs_diff(width);
    for candidate in DISPLAY_MODE_DIMENSIONS {
        let distance = candidate.0.abs_diff(width);
        if distance < best_distance {
            chosen = candidate;
            best_distance = distance;
        }
    }
    chosen
}

/// Write a `DXGI_MODE_DESC` (28 bytes) at `address`.
fn write_mode_desc(engine: &mut dyn CpuEngine, address: u64, mode: DisplayMode) -> Result<()> {
    write_u32(engine, address + MODE_WIDTH, mode.width)?;
    write_u32(engine, address + MODE_HEIGHT, mode.height)?;
    write_u32(
        engine,
        address + MODE_REFRESH_NUMERATOR_OFFSET,
        mode.numerator,
    )?;
    write_u32(
        engine,
        address + MODE_REFRESH_DENOMINATOR_OFFSET,
        mode.denominator,
    )?;
    write_u32(engine, address + MODE_FORMAT, mode.format)?;
    write_u32(
        engine,
        address + MODE_SCANLINE_ORDER,
        MODE_SCANLINE_ORDER_UNSPECIFIED,
    )?;
    write_u32(engine, address + MODE_SCALING, MODE_SCALING_UNSPECIFIED)?;
    Ok(())
}

/// Write a `DXGI_MODE_DESC1` (32 bytes): a `DXGI_MODE_DESC` plus `BOOL Stereo`.
fn write_mode_desc1(engine: &mut dyn CpuEngine, address: u64, mode: DisplayMode) -> Result<()> {
    write_mode_desc(engine, address, mode)?;
    write_u32(engine, address + MODE_DESC_SIZE, 0)?;
    Ok(())
}

/// `GetDisplayModeList` (28-byte entries) and `GetDisplayModeList1` (32-byte
/// entries): a count probe when the guest passes no array, otherwise fill
/// `*pNumModes` entries and report how many were written.
fn handle_display_mode_list(
    ctx: &mut HandlerContext<'_>,
    format: u32,
    count_ptr: u64,
    out: u64,
    desc1: bool,
) -> Result<WinApiHandlerResult> {
    if count_ptr == 0 {
        return ctx.finish(E_INVALIDARG);
    }
    let modes = display_modes(format);
    if out == 0 {
        write_u32(&mut *ctx.engine, count_ptr, modes.len() as u32)?;
        return ctx.finish(S_OK);
    }
    let capacity = read_u32(&mut *ctx.engine, count_ptr)? as usize;
    let written = capacity.min(modes.len());
    let stride = if desc1 {
        MODE_DESC1_SIZE
    } else {
        MODE_DESC_SIZE
    };
    for (index, mode) in modes.iter().take(written).enumerate() {
        let address = out + (index as u64).saturating_mul(stride);
        if desc1 {
            write_mode_desc1(&mut *ctx.engine, address, *mode)?;
        } else {
            write_mode_desc(&mut *ctx.engine, address, *mode)?;
        }
    }
    write_u32(&mut *ctx.engine, count_ptr, written as u32)?;
    ctx.finish(S_OK)
}

/// `FindClosestMatchingMode` / `FindClosestMatchingMode1`: report the listed
/// mode closest to the width the guest asked for, keeping the format and the
/// refresh rate it asked for.
fn handle_find_closest_matching_mode(
    ctx: &mut HandlerContext<'_>,
    wanted: u64,
    out: u64,
    desc1: bool,
) -> Result<WinApiHandlerResult> {
    if out == 0 {
        return ctx.finish(E_POINTER);
    }
    let (requested_width, format, numerator, denominator) = if wanted == 0 {
        (
            DESKTOP_WIDTH,
            FORMAT_R8G8B8A8_UNORM,
            MODE_REFRESH_NUMERATOR,
            MODE_REFRESH_DENOMINATOR,
        )
    } else {
        let width = read_u32(&mut *ctx.engine, wanted + MODE_WIDTH)?;
        let format = read_u32(&mut *ctx.engine, wanted + MODE_FORMAT)?;
        let numerator = read_u32(&mut *ctx.engine, wanted + MODE_REFRESH_NUMERATOR_OFFSET)?;
        let denominator = read_u32(&mut *ctx.engine, wanted + MODE_REFRESH_DENOMINATOR_OFFSET)?;
        if numerator == 0 || denominator == 0 {
            // A zeroed refresh means "any"; 60 Hz is the answer.
            (
                width,
                format,
                MODE_REFRESH_NUMERATOR,
                MODE_REFRESH_DENOMINATOR,
            )
        } else {
            (width, format, numerator, denominator)
        }
    };
    let (width, height) = nearest_mode(requested_width);
    let mode = DisplayMode {
        width,
        height,
        numerator,
        denominator,
        format: reported_format(format),
    };
    if desc1 {
        write_mode_desc1(&mut *ctx.engine, out, mode)?;
    } else {
        write_mode_desc(&mut *ctx.engine, out, mode)?;
    }
    ctx.finish(S_OK)
}

// ── IDXGIFactory ───────────────────────────────────────────────────────────

/// `IDXGIFactory` … `IDXGIFactory7` (32 slots).
fn dispatch_factory(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(result) = handle_dxgi_iunknown(ctx, this, slot, FACTORY_IIDS)? {
        return Ok(result);
    }
    if let Some(result) = handle_dxgi_object(ctx, slot, ParentKind::Root)? {
        return Ok(result);
    }
    match slot {
        // 7: EnumAdapters(this, Adapter, ppAdapter)
        // 12: EnumAdapters1(this, Adapter, ppAdapter1)
        7 | 12 => {
            let index = low_u32(ctx.engine.read_rdx()?, "EnumAdapters")?;
            let ppv = ctx.engine.read_r8()?;
            enum_adapter(ctx, index, ppv)
        }
        // 8: MakeWindowAssociation(this, WindowHandle, Flags)
        8 => {
            let window = ctx.engine.read_rdx()?;
            let flags = low_u32(ctx.engine.read_r8()?, "MakeWindowAssociation")?;
            let dxgi = ctx.state.dxgi();
            dxgi.window_association = window;
            dxgi.window_association_flags = flags;
            ctx.finish(S_OK)
        }
        // 9: GetWindowAssociation(this, pWindowHandle)
        9 => {
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let window = ctx.state.dxgi().window_association;
            write_u64(&mut *ctx.engine, out, window)?;
            ctx.finish(S_OK)
        }
        // 10: CreateSwapChain(this, pDevice, pDesc, ppSwapChain)
        10 => {
            let device = ctx.engine.read_rdx()?;
            let desc = ctx.engine.read_r8()?;
            let ppv = ctx.engine.read_r9()?;
            let record = if desc == 0 {
                SwapChainRecord {
                    device,
                    ..SwapChainRecord::default()
                }
            } else {
                read_swap_chain_desc(ctx, desc, device)?
            };
            create_swap_chain(ctx, record, ppv)
        }
        // 13: IsCurrent -> TRUE: there is one adapter and it never goes away
        13 => ctx.finish(1),
        // 15: CreateSwapChainForHwnd(this, pDevice, hWnd, pDesc, pFullscreenDesc,
        //                            pRestrictToOutput, ppSwapChain)
        15 => {
            let device = ctx.engine.read_rdx()?;
            let hwnd = ctx.engine.read_r8()?;
            let desc = ctx.engine.read_r9()?;
            let ppv = arg(&mut *ctx.engine, 6)?;
            let mut record = if desc == 0 {
                SwapChainRecord::default()
            } else {
                read_swap_chain_desc1(ctx, desc)?
            };
            record.device = device;
            record.hwnd = hwnd;
            create_swap_chain(ctx, record, ppv)
        }
        // 24: CreateSwapChainForComposition(this, pDevice, pDesc,
        //                                   pRestrictToOutput, ppSwapChain)
        24 => {
            let device = ctx.engine.read_rdx()?;
            let desc = ctx.engine.read_r8()?;
            // R9 is pRestrictToOutput; ppSwapChain is the first stack argument.
            let ppv = arg(&mut *ctx.engine, 4)?;
            let mut record = if desc == 0 {
                SwapChainRecord::default()
            } else {
                read_swap_chain_desc1(ctx, desc)?
            };
            record.device = device;
            create_swap_chain(ctx, record, ppv)
        }
        // 25: GetCreationFlags -> the flags WIE was created with, i.e. none
        25 => ctx.finish(0),
        // 26: EnumAdapterByLuid(this, AdapterLuid, riid, ppvAdapter)
        26 => {
            let luid = ctx.engine.read_rdx()?;
            let ppv = ctx.engine.read_r9()?;
            if ppv == 0 {
                return ctx.finish(E_POINTER);
            }
            let ours = u64::from(ADAPTER_LUID_LOW) | (u64::from(ADAPTER_LUID_HIGH as u32) << 32);
            if luid != ours {
                write_u64(&mut *ctx.engine, ppv, 0)?;
                return ctx.finish(DXGI_ERROR_NOT_FOUND);
            }
            enum_adapter(ctx, 0, ppv)
        }
        // 27: EnumWarpAdapter(this, riid, ppvAdapter) — WIE has no WARP device
        27 => {
            let ppv = ctx.engine.read_r8()?;
            if ppv == 0 {
                return ctx.finish(E_POINTER);
            }
            write_u64(&mut *ctx.engine, ppv, 0)?;
            ctx.finish(DXGI_ERROR_NOT_FOUND)
        }
        // 28: CheckFeatureSupport(this, Feature, pFeatureSupportData,
        //                         FeatureSupportDataSize)
        28 => {
            let feature = low_u32(ctx.engine.read_rdx()?, "CheckFeatureSupport")?;
            let data = ctx.engine.read_r8()?;
            let size = low_u32(ctx.engine.read_r9()?, "CheckFeatureSupport")?;
            if data == 0 || size < 4 {
                return ctx.finish(E_INVALIDARG);
            }
            match feature {
                // Tearing is a compositor decision the host presenter makes, so
                // the feature is genuinely available; a guest that checks before
                // asking for `DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING` gets a yes.
                FEATURE_PRESENT_ALLOW_TEARING => write_u32(&mut *ctx.engine, data, 1)?,
                _ => return ctx.finish(E_INVALIDARG),
            }
            ctx.finish(S_OK)
        }
        // 29: EnumAdapterByGpuPreference(this, Adapter, GpuPreference, riid,
        //                                ppvAdapter) — one adapter, so every
        //     preference resolves to index 0
        29 => {
            let index = low_u32(ctx.engine.read_rdx()?, "EnumAdapterByGpuPreference")?;
            let ppv = arg(&mut *ctx.engine, 4)?;
            enum_adapter(ctx, index, ppv)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// `EnumAdapters`, `EnumAdapters1`, `EnumAdapterByGpuPreference` and
/// `EnumAdapterByLuid`: WIE has one adapter, so index 0 answers it and every
/// other index is `DXGI_ERROR_NOT_FOUND`.
fn enum_adapter(ctx: &mut HandlerContext<'_>, index: u32, ppv: u64) -> Result<WinApiHandlerResult> {
    if ppv == 0 {
        return ctx.finish(E_POINTER);
    }
    if index != 0 {
        write_u64(&mut *ctx.engine, ppv, 0)?;
        return ctx.finish(DXGI_ERROR_NOT_FOUND);
    }
    let adapter = alloc_object(ctx, HostComIface::DxgiAdapter, ADAPTER_SLOTS)?;
    hand_out_object(ctx, adapter, ppv)
}

/// Read a guest `DXGI_SWAP_CHAIN_DESC` into a swap-chain record.
fn read_swap_chain_desc(
    ctx: &mut HandlerContext<'_>,
    desc: u64,
    device: u64,
) -> Result<SwapChainRecord> {
    Ok(SwapChainRecord {
        width: read_u32(&mut *ctx.engine, desc + SWAP_CHAIN_DESC_WIDTH)?,
        height: read_u32(&mut *ctx.engine, desc + SWAP_CHAIN_DESC_HEIGHT)?,
        format: read_u32(&mut *ctx.engine, desc + SWAP_CHAIN_DESC_FORMAT)?,
        buffer_count: read_u32(&mut *ctx.engine, desc + SWAP_CHAIN_DESC_BUFFER_COUNT)?,
        hwnd: read_u64(&mut *ctx.engine, desc + SWAP_CHAIN_DESC_OUTPUT_WINDOW)?,
        device,
        windowed: read_u32(&mut *ctx.engine, desc + SWAP_CHAIN_DESC_WINDOWED)? != 0,
        alpha_mode: ALPHA_MODE_IGNORE,
        fullscreen: false,
        present_count: 0,
        shown_until: None,
    })
}

/// Read a guest `DXGI_SWAP_CHAIN_DESC1` into a swap-chain record. The window is
/// a separate argument on every `…ForHwnd` / `…ForComposition` call.
fn read_swap_chain_desc1(ctx: &mut HandlerContext<'_>, desc: u64) -> Result<SwapChainRecord> {
    Ok(SwapChainRecord {
        width: read_u32(&mut *ctx.engine, desc + SWAP_CHAIN_DESC1_WIDTH)?,
        height: read_u32(&mut *ctx.engine, desc + SWAP_CHAIN_DESC1_HEIGHT)?,
        format: read_u32(&mut *ctx.engine, desc + SWAP_CHAIN_DESC1_FORMAT)?,
        buffer_count: read_u32(&mut *ctx.engine, desc + SWAP_CHAIN_DESC1_BUFFER_COUNT)?,
        alpha_mode: read_u32(&mut *ctx.engine, desc + SWAP_CHAIN_DESC1_ALPHA_MODE)?,
        ..SwapChainRecord::default()
    })
}

/// The client size of the window a chain shows in, which a zero width or height
/// stands for. `None` for a composition chain, which has no window.
fn window_size(state: &mut WinApiState, hwnd: u64) -> Option<(u32, u32)> {
    let (width, height) = (hwnd != 0).then(|| crate::user32::window_client_size(state, hwnd))?;
    Some((width.unsigned_abs(), height.unsigned_abs()))
}

/// Allocate a chain for `record`, keep the record under the object's VA, and
/// hand the pointer out.
fn create_swap_chain(
    ctx: &mut HandlerContext<'_>,
    mut record: SwapChainRecord,
    ppv: u64,
) -> Result<WinApiHandlerResult> {
    if ppv == 0 {
        return ctx.finish(E_POINTER);
    }
    if record.buffer_count == 0 {
        // A chain with no backbuffer cannot serve `GetBuffer` for any index.
        return ctx.finish(DXGI_ERROR_INVALID_CALL);
    }
    let (width, height) = window_size(ctx.state, record.hwnd).unwrap_or((1, 1));
    if record.width == 0 {
        record.width = width;
    }
    if record.height == 0 {
        record.height = height;
    }
    record.format = reported_format(record.format);
    let Some(chain) = alloc_object(ctx, HostComIface::DxgiSwapChain, SWAP_CHAIN_SLOTS)? else {
        return ctx.finish(E_OUTOFMEMORY);
    };
    ctx.state.dxgi().swap_chains.insert(chain, record);
    write_u64(&mut *ctx.engine, ppv, chain)?;
    ctx.finish(S_OK)
}

// ── Singleton DXGI exports ─────────────────────────────────────────────────

/// `HRESULT CreateDXGIFactory(REFIID riid, void **ppFactory)`
fn handle_create_dxgi_factory(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let riid = ctx.engine.read_rcx()?;
    let ppv = ctx.engine.read_rdx()?;
    create_factory(ctx, riid, ppv)
}

/// `HRESULT CreateDXGIFactory1(REFIID riid, void **ppFactory)`
///
/// Answered from the same factory: the `1` in the name describes the interface
/// the guest wants back, and one COM object serves the whole version ladder.
fn handle_create_dxgi_factory1(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let riid = ctx.engine.read_rcx()?;
    let ppv = ctx.engine.read_rdx()?;
    create_factory(ctx, riid, ppv)
}

/// `HRESULT CreateDXGIFactory2(UINT Flags, REFIID riid, void **ppFactory)`
fn handle_create_dxgi_factory2(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let flags = low_u32(ctx.engine.read_rcx()?, "CreateDXGIFactory2")?;
    let riid = ctx.engine.read_rdx()?;
    let ppv = ctx.engine.read_r8()?;
    if flags & !DXGI_CREATE_FACTORY_DEBUG != 0 {
        return ctx.finish(E_INVALIDARG);
    }
    create_factory(ctx, riid, ppv)
}

/// The body of the three `CreateDXGIFactory*` exports.
fn create_factory(
    ctx: &mut HandlerContext<'_>,
    riid: u64,
    ppv: u64,
) -> Result<WinApiHandlerResult> {
    if ppv == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, ppv, 0)?;
    if riid != 0 && !iid_accepted(FACTORY_IIDS, &read_iid(ctx, riid)?) {
        return ctx.finish(E_NOINTERFACE);
    }
    let factory = alloc_object(ctx, HostComIface::DxgiFactory, FACTORY_SLOTS)?;
    hand_out_object(ctx, factory, ppv)
}

/// `HRESULT DXGIDeclareAdapterRemovalSupport(void)`
///
/// The call asks DXGI to survive adapter removal instead of taking the process
/// down with it. WIE's single adapter is the host GPU and has no removal path, so
/// there is nothing to opt into and the request is already satisfied.
fn handle_declare_adapter_removal_support(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    ctx.finish(S_OK)
}

/// `HRESULT DXGIGetDebugInterface(REFIID riid, void **ppDebug)`
///
/// There is no debug layer to hand out: WIE validates its own Metal arguments
/// through `safe-metal`, which has no `IDXGIDebug`-shaped surface.
fn handle_get_debug_interface(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let ppv = ctx.engine.read_rdx()?;
    if ppv == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, ppv, 0)?;
    ctx.finish(E_NOINTERFACE)
}

/// `HRESULT DXGIGetDebugInterface1(UINT Flags, REFIID riid, void **ppDebug)`
fn handle_get_debug_interface1(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let ppv = ctx.engine.read_r8()?;
    if ppv == 0 {
        return ctx.finish(E_POINTER);
    }
    write_u64(&mut *ctx.engine, ppv, 0)?;
    ctx.finish(E_NOINTERFACE)
}

// ── IDXGIAdapter ───────────────────────────────────────────────────────────

/// `IDXGIAdapter` … `IDXGIAdapter4` (19 slots).
fn dispatch_adapter(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(result) = handle_dxgi_iunknown(ctx, this, slot, ADAPTER_IIDS)? {
        return Ok(result);
    }
    if let Some(result) = handle_dxgi_object(ctx, slot, ParentKind::Factory)? {
        return Ok(result);
    }
    match slot {
        // 7: EnumOutputs(this, Output, ppOutput)
        7 => {
            let index = low_u32(ctx.engine.read_rdx()?, "EnumOutputs")?;
            let ppv = ctx.engine.read_r8()?;
            if ppv == 0 {
                return ctx.finish(E_POINTER);
            }
            if index != 0 {
                write_u64(&mut *ctx.engine, ppv, 0)?;
                return ctx.finish(DXGI_ERROR_NOT_FOUND);
            }
            let output = alloc_object(ctx, HostComIface::DxgiOutput, OUTPUT_SLOTS)?;
            hand_out_object(ctx, output, ppv)
        }
        // 8: GetDesc(this, pDesc)
        8 => handle_adapter_get_desc(ctx, AdapterDescKind::Plain),
        // 9: CheckInterfaceSupport(this, InterfaceName, pUMDVersion)
        9 => handle_check_interface_support(ctx),
        // 10: GetDesc1(this, pDesc1)
        10 => handle_adapter_get_desc(ctx, AdapterDescKind::Flags),
        // 11: GetDesc2(this, pDesc2), 18: GetDesc3(this, pDesc3)
        11 | 18 => handle_adapter_get_desc(ctx, AdapterDescKind::Preemption),
        _ => ctx.finish(E_NOTIMPL),
    }
}

// ── IDXGIOutput ────────────────────────────────────────────────────────────

/// `IDXGIOutput` / `IDXGIOutput1` (23 slots).
fn dispatch_output(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(result) = handle_dxgi_iunknown(ctx, this, slot, OUTPUT_IIDS)? {
        return Ok(result);
    }
    if let Some(result) = handle_dxgi_object(ctx, slot, ParentKind::Adapter)? {
        return Ok(result);
    }
    match slot {
        // 7: GetDesc(this, pDesc)
        7 => {
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            write_utf16_c_string(
                &mut *ctx.engine,
                out,
                OUTPUT_DESC_DEVICE_NAME_UNITS,
                OUTPUT_DEVICE_NAME,
            )?;
            write_i32(&mut *ctx.engine, out + OUTPUT_DESC_RECT, 0)?;
            write_i32(&mut *ctx.engine, out + OUTPUT_DESC_RECT + 4, 0)?;
            write_i32(
                &mut *ctx.engine,
                out + OUTPUT_DESC_RECT + 8,
                DESKTOP_WIDTH as i32,
            )?;
            write_i32(
                &mut *ctx.engine,
                out + OUTPUT_DESC_RECT + 12,
                DESKTOP_HEIGHT as i32,
            )?;
            write_u32(&mut *ctx.engine, out + OUTPUT_DESC_ATTACHED_TO_DESKTOP, 1)?;
            write_u32(
                &mut *ctx.engine,
                out + OUTPUT_DESC_ROTATION,
                ROTATION_IDENTITY,
            )?;
            // The handle `user32` gives: Chromium looks for the output of the
            // primary monitor, and without one sleeps between its frames.
            let monitor = crate::user32::FAKE_MONITOR_HANDLE;
            write_u64(&mut *ctx.engine, out + OUTPUT_DESC_MONITOR, monitor)?;
            ctx.finish(S_OK)
        }
        // 8: GetDisplayModeList(this, EnumFormat, Flags, pNumModes, pDesc)
        8 => {
            let format = low_u32(ctx.engine.read_rdx()?, "GetDisplayModeList")?;
            let count_ptr = ctx.engine.read_r9()?;
            let out = arg(&mut *ctx.engine, 4)?;
            handle_display_mode_list(ctx, format, count_ptr, out, false)
        }
        // 9: FindClosestMatchingMode(this, pModeToMatch, pClosestMatch,
        //                             pConcernedDevice)
        9 => {
            let wanted = ctx.engine.read_rdx()?;
            let out = ctx.engine.read_r8()?;
            handle_find_closest_matching_mode(ctx, wanted, out, false)
        }
        // 10: WaitForVBlank — what paces Chromium's frames. An answer that comes
        //     at once reads as a display that is off.
        10 => {
            let context = crate::idle::IdleContext::Persistent;
            if crate::idle::IdlePolicy::from_env_for(context).should_park_sleep() {
                let reason = crate::HostParkReason::VBlank;
                return Err(crate::WinApiControlSignal::HostPark { reason }.into());
            }
            ctx.finish(S_OK)
        }
        // 11: TakeOwnership, 12: ReleaseOwnership — exclusive fullscreen is a
        //     state WIE keeps nowhere, so the handover is already complete
        11 | 12 => ctx.finish(S_OK),
        // 19: GetDisplayModeList1(this, EnumFormat, Flags, pNumModes, pDesc1)
        19 => {
            let format = low_u32(ctx.engine.read_rdx()?, "GetDisplayModeList1")?;
            let count_ptr = ctx.engine.read_r9()?;
            let out = arg(&mut *ctx.engine, 4)?;
            handle_display_mode_list(ctx, format, count_ptr, out, true)
        }
        // 20: FindClosestMatchingMode1(this, pModeToMatch, pClosestMatch,
        //                              pConcernedDevice)
        20 => {
            let wanted = ctx.engine.read_rdx()?;
            let out = ctx.engine.read_r8()?;
            handle_find_closest_matching_mode(ctx, wanted, out, true)
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

// ── Rendering and presentation ─────────────────────────────────────────────
//
// A swap chain owns an offscreen target (`crate::gpu::RenderTarget`) created at
// its own size. `GetBuffer` hands out a D3D11 texture viewed onto that target
// when the guest asks for one, so a D3D11 device can create a render-target
// view on the backbuffer and draw the frame `Present` publishes; a guest that
// asks for an `IDXGISurface` gets the CPU-mappable surface it always did.
//
// `Present` publishes the target's finished surface through `crate::present`:
// the host presenter sets that `IOSurface` as its layer's contents with no CPU
// copy, and the frame-capture hash reads it back only when it needs bytes.

/// Test hook (and the type of `ID3D11Texture2D`) = `{6F15AAF2-D208-4E89-9AB4-489535D34F9C}`.
///
/// A `GUID` in memory is `{ u32, u16, u16, u8[8] }` little-endian. This is the one
/// D3D11 interface id `GetBuffer` has to recognise: a guest that passes it wants
/// a real `ID3D11Texture2D` back, not an `IDXGISurface`.
const IID_ID3D11_TEXTURE2D: [u8; 16] = [
    0xF2, 0xAA, 0x15, 0x6F, 0x08, 0xD2, 0x89, 0x4E, 0x9A, 0xB4, 0x48, 0x95, 0x35, 0xD3, 0x4F, 0x9C,
];

/// The render target of `chain`, created at the chain's size on first use.
///
/// `None` on a host without Metal, or when the chain's size is not one the
/// device accepts — both of which leave the chain presenting nothing rather than
/// presenting garbage.
pub(crate) fn ensure_target(
    state: &mut WinApiState,
    chain: u64,
) -> Option<std::sync::Arc<RenderTarget>> {
    let (width, height) = state
        .dxgi()
        .swap_chains
        .get(&chain)
        .map(|record| (record.width.max(1), record.height.max(1)))?;
    let existing = state
        .dxgi()
        .swap_chain_targets
        .get(&chain)
        .filter(|target| target.matches(width, height))
        .map(std::sync::Arc::clone);
    if let Some(target) = existing {
        return Some(target);
    }
    let device = shared_gpu()?;
    match RenderTarget::new(device, width, height) {
        Ok(target) => {
            let target = std::sync::Arc::new(target);
            state
                .dxgi()
                .swap_chain_targets
                .insert(chain, std::sync::Arc::clone(&target));
            Some(target)
        }
        Err(error) => {
            tracing::warn!(
                target: "wiegui",
                %error,
                chain,
                width,
                height,
                "DXGI: no render target for this swap chain"
            );
            None
        }
    }
}

/// The render target a chain already has, without creating one.
fn existing_target(state: &mut WinApiState, chain: u64) -> Option<std::sync::Arc<RenderTarget>> {
    state
        .dxgi()
        .swap_chain_targets
        .get(&chain)
        .map(std::sync::Arc::clone)
}

/// Allocate an `IDXGIAdapter` object — the one adapter a device's
/// `IDXGIDevice::GetAdapter` hands out.
pub(crate) fn create_adapter_object(ctx: &mut HandlerContext<'_>) -> Result<Option<u64>> {
    alloc_object(ctx, HostComIface::DxgiAdapter, ADAPTER_SLOTS)
}

/// The body of `D3D11CreateDeviceAndSwapChain`'s swap chain: a chain against a
/// device this process just created.
pub(crate) fn create_swap_chain_for_device(
    ctx: &mut HandlerContext<'_>,
    description: u64,
    device: u64,
    out: u64,
) -> Result<WinApiHandlerResult> {
    let record = read_swap_chain_desc(ctx, description, device)?;
    create_swap_chain(ctx, record, out)
}

/// `IDXGISwapChain::Present`: publish the backbuffer's finished frame.
///
/// A chain with no window (a composition chain), with no target, or with nothing
/// rendered yet publishes nothing — the presenter keeps the frame it had rather
/// than showing a black one. The present counter still advances, because
/// `GetLastPresentCount` is what a guest uses to pace itself.
pub(crate) fn publish_swap_chain_frame(state: &mut WinApiState, chain: u64) {
    let Some(target) = existing_target(state, chain) else {
        return;
    };
    let (hwnd, alpha_mode) = state
        .dxgi()
        .swap_chains
        .get(&chain)
        .map_or((0, ALPHA_MODE_IGNORE), |record| {
            (record.hwnd, record.alpha_mode)
        });
    match target.present_drawn() {
        Ok(true) if hwnd != 0 => {}
        // Nothing was drawn into the chain yet, or it shows nowhere.
        Ok(_) => {
            tracing::trace!(target: "wiegui", chain, hwnd, "DXGI: no frame to publish");
            return;
        }
        Err(error) => {
            tracing::warn!(target: "wiegui", %error, chain, "DXGI: frame not presented");
            return;
        }
    }
    let hwnd = crate::handles::Hwnd::from(hwnd);
    let present = state.present();
    // Before the frame: the host window is created for the first one.
    present
        .channel
        .set_translucent(hwnd, alpha_mode == ALPHA_MODE_PREMULTIPLIED);
    present.publish_gpu_frame(hwnd, target);
}

/// The texture a DirectComposition surface is drawn through. The surface is a
/// one-buffer swap chain under its own address, so its frames take the same
/// path to the window as any chain's.
///
/// `crate::dcomp` binds it to the window and publishes it at `Commit`.
pub(crate) fn composition_surface_texture(
    ctx: &mut HandlerContext<'_>,
    surface: u64,
    shape: &crate::dcomp::CompSurface,
    out: u64,
) -> Result<WinApiHandlerResult> {
    let record = ctx.state.dxgi().swap_chains.entry(surface).or_default();
    record.width = shape.width;
    record.height = shape.height;
    record.buffer_count = 1;
    record.device = shape.device;
    record.alpha_mode = shape.alpha_mode;
    let Some(target) = ensure_target(ctx.state, surface) else {
        return ctx.finish(DXGI_ERROR_INVALID_CALL);
    };
    crate::d3d11::create_backbuffer_texture(ctx, surface, 0, target, out)
}

// ── IDXGISwapChain ─────────────────────────────────────────────────────────

/// Allocate the `IDXGISurface` guest COM object for buffer `buffer` of `chain`.
///
/// The record carries the chain and the buffer index, which is the link a
/// Direct2D target created over the surface follows to the render target that
/// holds the frame `Present` publishes.
///
/// `Ok(None)` when the chain is gone or the guest heap refused the object.
pub(crate) fn create_backbuffer_surface(
    ctx: &mut HandlerContext<'_>,
    chain: u64,
    buffer: u32,
) -> Result<Option<u64>> {
    let Some(record) = ctx.state.dxgi().swap_chains.get(&chain).copied() else {
        return Ok(None);
    };
    let Some(surface) = alloc_object(ctx, HostComIface::DxgiSurface, SURFACE_SLOTS)? else {
        return Ok(None);
    };
    ctx.state.dxgi().surfaces.insert(
        surface,
        SurfaceRecord {
            width: record.width,
            height: record.height,
            format: record.format,
            bits: 0,
            chain,
            buffer,
        },
    );
    Ok(Some(surface))
}

/// `IDXGISwapChain` … `IDXGISwapChain3` (40 slots).
fn dispatch_swap_chain(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(result) = handle_dxgi_iunknown(ctx, this, slot, SWAP_CHAIN_IIDS)? {
        return Ok(result);
    }
    if let Some(result) = handle_dxgi_object(ctx, slot, ParentKind::Unnamed)? {
        return Ok(result);
    }
    match slot {
        // 7: GetDevice(this, riid, ppDevice) — hand back the pointer the guest
        //    created the chain with, which is the device it already holds
        7 => {
            let ppv = ctx.engine.read_r8()?;
            if ppv == 0 {
                return ctx.finish(E_POINTER);
            }
            let device = ctx
                .state
                .dxgi()
                .swap_chains
                .get(&this)
                .map_or(0, |chain| chain.device);
            if device == 0 {
                write_u64(&mut *ctx.engine, ppv, 0)?;
                return ctx.finish(E_NOINTERFACE);
            }
            // The caller releases what it gets back.
            ctx.state.d3d11().add_device_ref(device);
            ctx.state.d3d10().add_device_ref(device);
            write_u64(&mut *ctx.engine, ppv, device)?;
            ctx.finish(S_OK)
        }
        // 8: Present(this, SyncInterval, Flags)
        // 22: Present1(this, SyncInterval, PresentFlags, pPresentParameters)
        8 | 22 => {
            let Some(mut chain) = ctx.state.dxgi().swap_chains.get(&this).copied() else {
                return ctx.finish(DXGI_ERROR_INVALID_CALL);
            };
            chain.present_count = chain.present_count.saturating_add(1);
            // An interval is 1 to 4 refreshes; 0 does not wait for the display.
            let interval = low_u32(ctx.engine.read_rdx()?, "Present")?.min(4);
            let mut wait = std::time::Duration::ZERO;
            if interval > 0 {
                let now = std::time::Instant::now();
                let (end, room) = crate::idle::queue_frame(chain.shown_until, now, interval);
                (chain.shown_until, wait) = (Some(end), room);
            }
            ctx.state.dxgi().swap_chains.insert(this, chain);
            ctx.state.present().channel.record_d3d9_present();
            publish_swap_chain_frame(ctx.state, this);
            let context = crate::idle::IdleContext::Persistent;
            let milliseconds = u64::try_from(wait.as_millis()).unwrap_or(0);
            if milliseconds > 0
                && crate::idle::IdlePolicy::from_env_for(context).should_park_sleep()
            {
                // Completes the call with zero, which is `S_OK`.
                let reason = crate::HostParkReason::Sleep { milliseconds };
                return Err(crate::WinApiControlSignal::HostPark { reason }.into());
            }
            ctx.finish(S_OK)
        }
        // 9: GetBuffer(this, Buffer, riid, ppSurface)
        9 => {
            let index = low_u32(ctx.engine.read_rdx()?, "GetBuffer")?;
            let riid = ctx.engine.read_r8()?;
            let ppv = ctx.engine.read_r9()?;
            if ppv == 0 {
                return ctx.finish(E_POINTER);
            }
            write_u64(&mut *ctx.engine, ppv, 0)?;
            // A back buffer is two interfaces at once: the `IDXGISurface` every
            // buffer has, and the `ID3D11Texture2D` a D3D11 guest pairs with
            // it. Any other IID is refused here, before either is allocated.
            let wanted = if riid == 0 {
                None
            } else {
                Some(read_iid(ctx, riid)?)
            };
            let wants_texture = wanted == Some(IID_ID3D11_TEXTURE2D);
            if let Some(iid) = wanted
                && !wants_texture
                && !iid_accepted(SURFACE_IIDS, &iid)
            {
                return ctx.finish(E_NOINTERFACE);
            }
            let serves = ctx
                .state
                .dxgi()
                .swap_chains
                .get(&this)
                .is_some_and(|chain| index < chain.buffer_count);
            if !serves {
                return ctx.finish(DXGI_ERROR_INVALID_CALL);
            }
            // A guest that asked for an `ID3D11Texture2D` gets the real thing:
            // a texture whose texels are the chain's render target, which is
            // what makes `CreateRenderTargetView` + `Draw` + `Present` one path.
            if wants_texture {
                let Some(target) = ensure_target(ctx.state, this) else {
                    return ctx.finish(DXGI_ERROR_INVALID_CALL);
                };
                return crate::d3d11::create_backbuffer_texture(ctx, this, index, target, ppv);
            }
            let surface = create_backbuffer_surface(ctx, this, index)?;
            hand_out_object(ctx, surface, ppv)
        }
        // 10: SetFullscreenState(this, Fullscreen, pTarget)
        10 => {
            let fullscreen = low_u32(ctx.engine.read_rdx()?, "SetFullscreenState")? != 0;
            let Some(mut chain) = ctx.state.dxgi().swap_chains.get(&this).copied() else {
                return ctx.finish(DXGI_ERROR_INVALID_CALL);
            };
            chain.fullscreen = fullscreen;
            ctx.state.dxgi().swap_chains.insert(this, chain);
            ctx.finish(S_OK)
        }
        // 11: GetFullscreenState(this, pFullscreen, ppTarget)
        11 => {
            let out = ctx.engine.read_rdx()?;
            let target = ctx.engine.read_r8()?;
            let Some(chain) = ctx.state.dxgi().swap_chains.get(&this).copied() else {
                return ctx.finish(DXGI_ERROR_INVALID_CALL);
            };
            if out != 0 {
                write_u32(&mut *ctx.engine, out, u32::from(chain.fullscreen))?;
            }
            if target != 0 {
                // Exclusive fullscreen names an output; WIE keeps no such lock.
                write_u64(&mut *ctx.engine, target, 0)?;
            }
            ctx.finish(S_OK)
        }
        // 12: GetDesc(this, pDesc)
        12 => {
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(chain) = ctx.state.dxgi().swap_chains.get(&this).copied() else {
                return ctx.finish(DXGI_ERROR_INVALID_CALL);
            };
            write_u32(&mut *ctx.engine, out + SWAP_CHAIN_DESC_WIDTH, chain.width)?;
            write_u32(&mut *ctx.engine, out + SWAP_CHAIN_DESC_HEIGHT, chain.height)?;
            write_u32(
                &mut *ctx.engine,
                out + SWAP_CHAIN_DESC_REFRESH_NUMERATOR,
                MODE_REFRESH_NUMERATOR,
            )?;
            write_u32(
                &mut *ctx.engine,
                out + SWAP_CHAIN_DESC_REFRESH_DENOMINATOR,
                MODE_REFRESH_DENOMINATOR,
            )?;
            write_u32(&mut *ctx.engine, out + SWAP_CHAIN_DESC_FORMAT, chain.format)?;
            write_u32(
                &mut *ctx.engine,
                out + SWAP_CHAIN_DESC_SCANLINE_ORDER,
                MODE_SCANLINE_ORDER_UNSPECIFIED,
            )?;
            write_u32(
                &mut *ctx.engine,
                out + SWAP_CHAIN_DESC_SCALING,
                MODE_SCALING_UNSPECIFIED,
            )?;
            write_u32(&mut *ctx.engine, out + SWAP_CHAIN_DESC_SAMPLE_COUNT, 1)?;
            write_u32(&mut *ctx.engine, out + SWAP_CHAIN_DESC_SAMPLE_QUALITY, 0)?;
            write_u32(
                &mut *ctx.engine,
                out + SWAP_CHAIN_DESC_BUFFER_USAGE,
                DXGI_USAGE_RENDER_TARGET_OUTPUT,
            )?;
            write_u32(
                &mut *ctx.engine,
                out + SWAP_CHAIN_DESC_BUFFER_COUNT,
                chain.buffer_count,
            )?;
            write_u64(
                &mut *ctx.engine,
                out + SWAP_CHAIN_DESC_OUTPUT_WINDOW,
                chain.hwnd,
            )?;
            write_u32(
                &mut *ctx.engine,
                out + SWAP_CHAIN_DESC_WINDOWED,
                u32::from(chain.windowed),
            )?;
            write_u32(
                &mut *ctx.engine,
                out + SWAP_CHAIN_DESC_SWAP_EFFECT,
                SWAP_EFFECT_DISCARD,
            )?;
            write_u32(&mut *ctx.engine, out + SWAP_CHAIN_DESC_FLAGS, 0)?;
            ctx.finish(S_OK)
        }
        // 13: ResizeBuffers(this, BufferCount, Width, Height, NewFormat,
        //                    SwapChainFlags)
        // 39: ResizeBuffers1, whose two more arguments only Direct3D 12 needs
        13 | 39 => {
            let count = low_u32(ctx.engine.read_rdx()?, "ResizeBuffers")?;
            let width = low_u32(ctx.engine.read_r8()?, "ResizeBuffers")?;
            let height = low_u32(ctx.engine.read_r9()?, "ResizeBuffers")?;
            let format = low_u32(arg(&mut *ctx.engine, 4)?, "ResizeBuffers")?;
            let Some(mut chain) = ctx.state.dxgi().swap_chains.get(&this).copied() else {
                return ctx.finish(DXGI_ERROR_INVALID_CALL);
            };
            // Zero buffers and an unknown format leave that field alone; a zero
            // width or height takes the window's.
            if count != 0 {
                chain.buffer_count = count;
            }
            let window = window_size(ctx.state, chain.hwnd).unwrap_or((chain.width, chain.height));
            chain.width = if width == 0 { window.0 } else { width };
            chain.height = if height == 0 { window.1 } else { height };
            if format != FORMAT_UNKNOWN {
                chain.format = format;
            }
            ctx.state.dxgi().swap_chains.insert(this, chain);
            // The old target is the wrong size now: drop it, so the next
            // `GetBuffer` or `Present` creates one that matches. A published
            // frame may still hold the old target, which is why it is
            // reference-counted rather than freed here.
            ctx.state.dxgi().swap_chain_targets.remove(&this);
            ctx.finish(S_OK)
        }
        // 14: ResizeTarget(this, pNewTargetParameters) — the target is the
        //     guest's own window; there is no display mode to renegotiate
        14 => ctx.finish(S_OK),
        // 17: GetLastPresentCount(this, pLastPresentCount)
        17 => {
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let count = ctx
                .state
                .dxgi()
                .swap_chains
                .get(&this)
                .map_or(0, |chain| chain.present_count);
            write_u32(&mut *ctx.engine, out, count)?;
            ctx.finish(S_OK)
        }
        // 18: GetDesc1(this, pDesc1)
        18 => {
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(chain) = ctx.state.dxgi().swap_chains.get(&this).copied() else {
                return ctx.finish(DXGI_ERROR_INVALID_CALL);
            };
            write_u32(&mut *ctx.engine, out + SWAP_CHAIN_DESC1_WIDTH, chain.width)?;
            write_u32(
                &mut *ctx.engine,
                out + SWAP_CHAIN_DESC1_HEIGHT,
                chain.height,
            )?;
            write_u32(
                &mut *ctx.engine,
                out + SWAP_CHAIN_DESC1_FORMAT,
                chain.format,
            )?;
            write_u32(&mut *ctx.engine, out + SWAP_CHAIN_DESC1_STEREO, 0)?;
            write_u32(&mut *ctx.engine, out + SWAP_CHAIN_DESC1_SAMPLE_COUNT, 1)?;
            write_u32(&mut *ctx.engine, out + SWAP_CHAIN_DESC1_SAMPLE_QUALITY, 0)?;
            write_u32(
                &mut *ctx.engine,
                out + SWAP_CHAIN_DESC1_BUFFER_USAGE,
                DXGI_USAGE_RENDER_TARGET_OUTPUT,
            )?;
            write_u32(
                &mut *ctx.engine,
                out + SWAP_CHAIN_DESC1_BUFFER_COUNT,
                chain.buffer_count,
            )?;
            write_u32(
                &mut *ctx.engine,
                out + SWAP_CHAIN_DESC1_SCALING,
                MODE_SCALING_UNSPECIFIED,
            )?;
            write_u32(
                &mut *ctx.engine,
                out + SWAP_CHAIN_DESC1_SWAP_EFFECT,
                SWAP_EFFECT_DISCARD,
            )?;
            write_u32(
                &mut *ctx.engine,
                out + SWAP_CHAIN_DESC1_ALPHA_MODE,
                chain.alpha_mode,
            )?;
            write_u32(&mut *ctx.engine, out + SWAP_CHAIN_DESC1_FLAGS, 0)?;
            ctx.finish(S_OK)
        }
        // 20: GetHwnd(this, pHwnd)
        20 => {
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let hwnd = ctx
                .state
                .dxgi()
                .swap_chains
                .get(&this)
                .map_or(0, |chain| chain.hwnd);
            write_u64(&mut *ctx.engine, out, hwnd)?;
            ctx.finish(S_OK)
        }
        // 29: SetSourceSize(this, Width, Height) — the whole buffer is shown
        29 => {
            let width = low_u32(ctx.engine.read_rdx()?, "SetSourceSize")?;
            let height = low_u32(ctx.engine.read_r8()?, "SetSourceSize")?;
            let chain = ctx.state.dxgi().swap_chains.get(&this).copied();
            let whole = chain.is_some_and(|chain| (chain.width, chain.height) == (width, height));
            ctx.finish(if whole { S_OK } else { DXGI_ERROR_INVALID_CALL })
        }
        // 30: GetSourceSize(this, pWidth, pHeight)
        30 => {
            let (width, height) = (ctx.engine.read_rdx()?, ctx.engine.read_r8()?);
            let Some(chain) = ctx.state.dxgi().swap_chains.get(&this).copied() else {
                return ctx.finish(DXGI_ERROR_INVALID_CALL);
            };
            if width == 0 || height == 0 {
                return ctx.finish(E_POINTER);
            }
            write_u32(&mut *ctx.engine, width, chain.width)?;
            write_u32(&mut *ctx.engine, height, chain.height)?;
            ctx.finish(S_OK)
        }
        // 31: SetMaximumFrameLatency(this, MaxLatency) — `Present` paces itself
        31 => ctx.finish(S_OK),
        // 32: GetMaximumFrameLatency(this, pMaxLatency)
        32 => {
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            write_u32(&mut *ctx.engine, out, 1)?;
            ctx.finish(S_OK)
        }
        // 33: GetFrameLatencyWaitableObject(this) — an event that stays set, as
        //     `Present` is what waits; the caller closes it
        33 => {
            ctx.engine.write_rcx(0)?;
            ctx.engine.write_rdx(1)?;
            ctx.engine.write_r8(1)?;
            ctx.engine.write_r9(0)?;
            crate::kernel32::handle_create_event_w(ctx)
        }
        // 34: SetMatrixTransform, 35: GetMatrixTransform — for XAML panels only
        34 | 35 => ctx.finish(DXGI_ERROR_INVALID_CALL),
        // 36: GetCurrentBackBufferIndex(this)
        36 => {
            let chain = ctx.state.dxgi().swap_chains.get(&this).copied();
            let index = chain.map_or(0, |chain| chain.present_count % chain.buffer_count.max(1));
            ctx.finish(u64::from(index))
        }
        // 37: CheckColorSpaceSupport(this, ColorSpace, pColorSpaceSupport)
        37 => {
            const PRESENT: u32 = 1;
            let space = low_u32(ctx.engine.read_rdx()?, "CheckColorSpaceSupport")?;
            let out = ctx.engine.read_r8()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let support = if space == COLOR_SPACE_SRGB {
                PRESENT
            } else {
                0
            };
            write_u32(&mut *ctx.engine, out, support)?;
            ctx.finish(S_OK)
        }
        // 38: SetColorSpace1(this, ColorSpace)
        38 => {
            let space = low_u32(ctx.engine.read_rdx()?, "SetColorSpace1")?;
            let known = space == COLOR_SPACE_SRGB;
            ctx.finish(if known { S_OK } else { E_INVALIDARG })
        }
        _ => ctx.finish(E_NOTIMPL),
    }
}

// ── IDXGISurface ───────────────────────────────────────────────────────────

/// `IDXGISurface` / `IDXGISurface1` (13 slots).
fn dispatch_surface(ctx: &mut HandlerContext<'_>, slot: u8) -> Result<WinApiHandlerResult> {
    let this = ctx.engine.read_rcx()?;
    if let Some(result) = handle_dxgi_iunknown(ctx, this, slot, SURFACE_IIDS)? {
        return Ok(result);
    }
    if let Some(result) = handle_dxgi_object(ctx, slot, ParentKind::Unnamed)? {
        return Ok(result);
    }
    match slot {
        // 7: GetDevice(this, riid, ppDevice) — the surface does not record which
        //    device produced its chain, and guessing one would hand the guest a
        //    pointer it never gave WIE
        7 => {
            let out = ctx.engine.read_r8()?;
            if out != 0 {
                write_u64(&mut *ctx.engine, out, 0)?;
            }
            ctx.finish(E_NOINTERFACE)
        }
        // 8: GetDesc(this, pDesc)
        8 => {
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(surface) = ctx.state.dxgi().surfaces.get(&this).copied() else {
                return ctx.finish(DXGI_ERROR_INVALID_CALL);
            };
            write_u32(&mut *ctx.engine, out + SURFACE_DESC_FORMAT, surface.format)?;
            write_u32(&mut *ctx.engine, out + SURFACE_DESC_SAMPLE_COUNT, 1)?;
            write_u32(&mut *ctx.engine, out + SURFACE_DESC_SAMPLE_QUALITY, 0)?;
            write_u32(
                &mut *ctx.engine,
                out + SURFACE_DESC_USAGE,
                DXGI_USAGE_RENDER_TARGET_OUTPUT,
            )?;
            write_u32(&mut *ctx.engine, out + SURFACE_DESC_WIDTH, surface.width)?;
            write_u32(&mut *ctx.engine, out + SURFACE_DESC_HEIGHT, surface.height)?;
            ctx.finish(S_OK)
        }
        // 9: Map(this, pLockedRect, MapFlags)
        9 => {
            let out = ctx.engine.read_rdx()?;
            if out == 0 {
                return ctx.finish(E_POINTER);
            }
            let Some(surface) = ctx.state.dxgi().surfaces.get(&this).copied() else {
                return ctx.finish(DXGI_ERROR_INVALID_CALL);
            };
            let bytes = surface.buffer_bytes();
            if bytes == 0 || bytes > MAX_SURFACE_BYTES {
                return ctx.finish(DXGI_ERROR_INVALID_CALL);
            }
            let bits = if surface.bits != 0 {
                // A second `Map` re-hands the same block: a guest's pixels must
                // survive an unmap/map cycle within one frame.
                surface.bits
            } else {
                let bits = ctx
                    .heap
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .alloc_coherent(&mut *ctx.engine, bytes);
                if bits == 0 {
                    return ctx.finish(E_OUTOFMEMORY);
                }
                scrub_guest(&mut *ctx.engine, bits, bytes)?;
                ctx.state
                    .dxgi()
                    .surfaces
                    .insert(this, SurfaceRecord { bits, ..surface });
                bits
            };
            let pitch = i32::try_from(surface.pitch()).unwrap_or(i32::MAX);
            write_i32(&mut *ctx.engine, out + MAPPED_RECT_PITCH, pitch)?;
            write_u64(&mut *ctx.engine, out + MAPPED_RECT_BITS, bits)?;
            ctx.finish(S_OK)
        }
        // 10: Unmap(this) — the block stays allocated, exactly as a real
        //     backbuffer's contents survive an unmap
        10 => ctx.finish(S_OK),
        _ => ctx.finish(E_NOTIMPL),
    }
}

/// Zero a freshly allocated guest block: `alloc_coherent` may hand back a
/// recycled block, and a mapped backbuffer must not show the previous guest's
/// pixels.
fn scrub_guest(engine: &mut dyn CpuEngine, address: u64, bytes: u64) -> Result<()> {
    let mut written = 0_u64;
    while written < bytes {
        let remaining = bytes - written;
        let chunk = usize::try_from(remaining.min(ZEROS.len() as u64)).unwrap_or(0);
        if chunk == 0 {
            break;
        }
        write_bytes(engine, address + written, &ZEROS[..chunk])?;
        written += chunk as u64;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use wie_cpu::IcedCpu;

    use super::*;
    use crate::WinApiState;
    use crate::test_support::{test_engine, test_environment, test_state};

    /// Guest scratch area: above the fixture heap window (`0x2000..0x10000`) and
    /// inside the fixture's mapped pages.
    const SCRATCH: u64 = 0x10000;
    /// The handler-entry `RSP` `crate::test_support` seeds.
    const STACK_TOP: u64 = 0x100_FF00;
    /// Offset of the first stack-passed argument from `RSP` at handler entry:
    /// 0x20 of shadow space plus the 8-byte return address.
    const FIRST_STACK_ARG: u64 = 0x28;

    /// Dispatch one slot with `args[0..4]` in `RCX`/`RDX`/`R8`/`R9` and anything
    /// beyond spilled to the stack, returning RAX.
    fn call(engine: &mut IcedCpu, state: &mut WinApiState, name: &str, args: &[u64]) -> u64 {
        let register = |index: usize| args.get(index).copied().unwrap_or(0);
        engine.write_rcx(register(0)).expect("write rcx");
        engine.write_rdx(register(1)).expect("write rdx");
        engine.write_r8(register(2)).expect("write r8");
        engine.write_r9(register(3)).expect("write r9");
        // Every handler `finish` pops the return address, so each call starts
        // from a fresh stack top with the dummy return address back in place.
        engine.write_rsp(STACK_TOP).expect("reset rsp");
        engine
            .mem_write(STACK_TOP, &0_u64.to_le_bytes())
            .expect("write return address");
        for (spilled, value) in args.iter().skip(4).enumerate() {
            let address = STACK_TOP + FIRST_STACK_ARG + (spilled as u64) * 8;
            engine
                .mem_write(address, &value.to_le_bytes())
                .expect("write a spilled argument");
        }
        dispatch_dxgi(
            &mut HandlerContext::new(engine, test_environment(), state),
            name,
        )
        .expect("dispatch")
        .expect("handler")
        .return_value
    }

    fn read_u32_at(engine: &mut IcedCpu, address: u64) -> u32 {
        let mut bytes = [0_u8; 4];
        engine.mem_read(address, &mut bytes).expect("read u32");
        u32::from_le_bytes(bytes)
    }

    fn read_u64_at(engine: &mut IcedCpu, address: u64) -> u64 {
        let mut bytes = [0_u8; 8];
        engine.mem_read(address, &mut bytes).expect("read u64");
        u64::from_le_bytes(bytes)
    }

    fn read_bytes_at(engine: &mut IcedCpu, address: u64, len: usize) -> Vec<u8> {
        let mut bytes = vec![0_u8; len];
        engine.mem_read(address, &mut bytes).expect("read bytes");
        bytes
    }

    /// `CreateDXGIFactory1` as the guest calls it: `(riid, ppFactory)`.
    fn open_factory(engine: &mut IcedCpu, state: &mut WinApiState) -> u64 {
        engine
            .mem_write(SCRATCH, &IID_IDXGI_FACTORY1)
            .expect("write IID_IDXGIFactory1");
        let status = call(
            engine,
            state,
            "createdxgifactory1",
            &[SCRATCH, SCRATCH + 0x20],
        );
        assert_eq!(status, S_OK, "CreateDXGIFactory1 must succeed");
        read_u64_at(engine, SCRATCH + 0x20)
    }

    /// The factory's single adapter, through `EnumAdapters1`.
    fn open_adapter(engine: &mut IcedCpu, state: &mut WinApiState, factory: u64) -> u64 {
        let status = call(
            engine,
            state,
            "IDXGIFactory::Slot012",
            &[factory, 0, SCRATCH + 0x40],
        );
        assert_eq!(status, S_OK, "EnumAdapters1(0) must succeed");
        read_u64_at(engine, SCRATCH + 0x40)
    }

    /// The adapter's single output, through `EnumOutputs`.
    fn open_output(engine: &mut IcedCpu, state: &mut WinApiState, adapter: u64) -> u64 {
        let status = call(
            engine,
            state,
            "IDXGIAdapter::Slot007",
            &[adapter, 0, SCRATCH + 0x60],
        );
        assert_eq!(status, S_OK, "EnumOutputs(0) must succeed");
        read_u64_at(engine, SCRATCH + 0x60)
    }

    /// A factory with one 64x64 swap chain, created through `CreateSwapChain` so
    /// the recorded rectangle is the guest's own.
    fn open_swap_chain(engine: &mut IcedCpu, state: &mut WinApiState) -> u64 {
        let factory = open_factory(engine, state);
        let desc = SCRATCH + 0x400;
        for (offset, value) in [
            (SWAP_CHAIN_DESC_WIDTH, 64_u32),
            (SWAP_CHAIN_DESC_HEIGHT, 64),
            (SWAP_CHAIN_DESC_FORMAT, FORMAT_R8G8B8A8_UNORM),
            (SWAP_CHAIN_DESC_SAMPLE_COUNT, 1),
            (SWAP_CHAIN_DESC_BUFFER_COUNT, 2),
            (SWAP_CHAIN_DESC_WINDOWED, 1),
        ] {
            engine
                .mem_write(desc + offset, &value.to_le_bytes())
                .expect("write DXGI_SWAP_CHAIN_DESC");
        }
        engine
            .mem_write(
                desc + SWAP_CHAIN_DESC_OUTPUT_WINDOW,
                &0xCAFE_u64.to_le_bytes(),
            )
            .expect("write the target HWND");
        let status = call(
            engine,
            state,
            "IDXGIFactory::Slot010",
            &[factory, 0xDEAD, desc, SCRATCH + 0x70],
        );
        assert_eq!(status, S_OK, "CreateSwapChain must succeed");
        read_u64_at(engine, SCRATCH + 0x70)
    }

    /// Chromium's GPU process stops itself when the chain has no
    /// `IDXGISwapChain3`.
    #[test]
    fn a_swap_chain_answers_to_its_third_version() {
        let mut engine = test_engine();
        let mut state = test_state();
        let chain = open_swap_chain(&mut engine, &mut state);
        for iid in [IID_IDXGI_SWAP_CHAIN2, IID_IDXGI_SWAP_CHAIN3] {
            engine.mem_write(SCRATCH, &iid).expect("write the IID");
            let args = [chain, SCRATCH, SCRATCH + 0x20];
            let status = call(&mut engine, &mut state, "IDXGISwapChain::Slot000", &args);
            assert_eq!(status, S_OK);
            assert_eq!(read_u64_at(&mut engine, SCRATCH + 0x20), chain);
        }
        let current = call(&mut engine, &mut state, "IDXGISwapChain::Slot036", &[chain]);
        assert_eq!(current, 0, "GetCurrentBackBufferIndex");
    }

    /// `CreateSwapChainForComposition(this, pDevice, pDesc, pRestrictToOutput,
    /// ppSwapChain)`: the chain comes back through the first stack argument,
    /// with a NULL `pRestrictToOutput` in R9 as Qt's RHI passes it.
    #[test]
    fn create_swap_chain_for_composition_writes_the_fifth_argument() {
        let mut engine = test_engine();
        let mut state = test_state();
        let factory = open_factory(&mut engine, &mut state);
        let desc = SCRATCH + 0x400;
        for (offset, value) in [
            (SWAP_CHAIN_DESC1_WIDTH, 64_u32),
            (SWAP_CHAIN_DESC1_HEIGHT, 32),
            (SWAP_CHAIN_DESC1_FORMAT, FORMAT_R8G8B8A8_UNORM),
            (SWAP_CHAIN_DESC1_BUFFER_COUNT, 2),
        ] {
            engine
                .mem_write(desc + offset, &value.to_le_bytes())
                .expect("write DXGI_SWAP_CHAIN_DESC1");
        }
        let status = call(
            &mut engine,
            &mut state,
            "IDXGIFactory::Slot024",
            &[factory, 0xDEAD, desc, 0, SCRATCH + 0x70],
        );
        assert_eq!(status, S_OK, "CreateSwapChainForComposition must succeed");
        assert_ne!(read_u64_at(&mut engine, SCRATCH + 0x70), 0);
    }

    /// Dispatch one `dcomp.dll` export or COM slot the way `call` dispatches
    /// `dxgi.dll`, for the tests that drive both sides of one flow.
    fn call_dcomp(engine: &mut IcedCpu, state: &mut WinApiState, name: &str, args: &[u64]) -> u64 {
        let register = |index: usize| args.get(index).copied().unwrap_or(0);
        engine.write_rcx(register(0)).expect("write rcx");
        engine.write_rdx(register(1)).expect("write rdx");
        engine.write_r8(register(2)).expect("write r8");
        engine.write_r9(register(3)).expect("write r9");
        engine.write_rsp(STACK_TOP).expect("reset rsp");
        engine
            .mem_write(STACK_TOP, &0_u64.to_le_bytes())
            .expect("write return address");
        for (spilled, value) in args.iter().skip(4).enumerate() {
            let address = STACK_TOP + FIRST_STACK_ARG + (spilled as u64) * 8;
            engine
                .mem_write(address, &value.to_le_bytes())
                .expect("write a spilled argument");
        }
        crate::dcomp::dispatch_dcomp(
            &mut HandlerContext::new(engine, test_environment(), state),
            name,
        )
        .expect("dispatch")
        .expect("handler")
        .return_value
    }

    /// Qt's path: `CreateSwapChainForComposition` records no `HWND`, and the
    /// chain reaches its window only through DirectComposition. Wiring the
    /// chain into a target for an `HWND` — target, root visual, `SetContent`,
    /// `SetRoot` — must bind the record to that window so `Present` has
    /// somewhere to publish; before the visual hangs under a target it must
    /// not.
    #[test]
    fn a_composition_swapchain_under_a_target_binds_to_the_targets_hwnd() {
        let mut engine = test_engine();
        let mut state = test_state();
        let factory = open_factory(&mut engine, &mut state);
        let desc = SCRATCH + 0x400;
        for (offset, value) in [
            (SWAP_CHAIN_DESC1_WIDTH, 64_u32),
            (SWAP_CHAIN_DESC1_HEIGHT, 32),
            (SWAP_CHAIN_DESC1_FORMAT, FORMAT_R8G8B8A8_UNORM),
            (SWAP_CHAIN_DESC1_BUFFER_COUNT, 2),
        ] {
            engine
                .mem_write(desc + offset, &value.to_le_bytes())
                .expect("write DXGI_SWAP_CHAIN_DESC1");
        }
        let status = call(
            &mut engine,
            &mut state,
            "IDXGIFactory::Slot024",
            &[factory, 0xDEAD, desc, 0, SCRATCH + 0x70],
        );
        assert_eq!(status, S_OK, "CreateSwapChainForComposition must succeed");
        let chain = read_u64_at(&mut engine, SCRATCH + 0x70);
        assert_ne!(chain, 0);
        assert_eq!(
            state.dxgi().swap_chains.get(&chain).map(|r| r.hwnd),
            Some(0),
            "a fresh composition chain has no window"
        );

        // A target for the window, a root visual showing the chain.
        let hwnd = 0xCAFE_u64;
        let status = call_dcomp(
            &mut engine,
            &mut state,
            "IDCompositionDevice::Slot6",
            &[0x44, hwnd, 1, SCRATCH + 0x80],
        );
        assert_eq!(status, S_OK, "CreateTargetForHwnd must succeed");
        let target = read_u64_at(&mut engine, SCRATCH + 0x80);
        assert_ne!(target, 0);
        let status = call_dcomp(
            &mut engine,
            &mut state,
            "IDCompositionDevice::Slot7",
            &[0x44, SCRATCH + 0x90],
        );
        assert_eq!(status, S_OK, "CreateVisual must succeed");
        let visual = read_u64_at(&mut engine, SCRATCH + 0x90);
        assert_ne!(visual, 0);
        let status = call_dcomp(
            &mut engine,
            &mut state,
            "IDCompositionVisual::Slot15",
            &[visual, chain],
        );
        assert_eq!(status, S_OK, "SetContent must succeed");
        assert_eq!(
            state.dxgi().swap_chains.get(&chain).map(|r| r.hwnd),
            Some(0),
            "content alone reaches no window: the visual hangs under no target"
        );

        // Hanging the visual under the target binds the chain to its window.
        let status = call_dcomp(
            &mut engine,
            &mut state,
            "IDCompositionTarget::Slot3",
            &[target, visual],
        );
        assert_eq!(status, S_OK, "SetRoot must succeed");
        assert_eq!(
            state.dxgi().swap_chains.get(&chain).map(|r| r.hwnd),
            Some(hwnd),
            "SetRoot binds the chain to the target's window"
        );

        // A commit re-affirms the binding without changing it.
        let status = call_dcomp(
            &mut engine,
            &mut state,
            "IDCompositionDevice::Slot3",
            &[0x44],
        );
        assert_eq!(status, S_OK, "Commit must succeed");
        assert_eq!(
            state.dxgi().swap_chains.get(&chain).map(|r| r.hwnd),
            Some(hwnd),
            "Commit keeps the binding"
        );
    }

    #[test]
    fn exports_cover_all_six_dxgi_entry_points() {
        let expected: &[&str] = &[
            "createdxgifactory",
            "createdxgifactory1",
            "createdxgifactory2",
            "dxgideclareadapterremovalsupport",
            "dxgigetdebuginterface",
            "dxgigetdebuginterface1",
        ];
        assert_eq!(EXPORTS, expected);
    }

    #[test]
    fn create_factory_rejects_an_unknown_iid() {
        let mut engine = test_engine();
        let mut state = test_state();
        // A valid GUID, but not one in the factory ladder.
        engine
            .mem_write(SCRATCH, &IID_IDXGI_ADAPTER)
            .expect("write an unrelated IID");
        let status = call(
            &mut engine,
            &mut state,
            "createdxgifactory",
            &[SCRATCH, SCRATCH + 0x20],
        );
        assert_eq!(status, E_NOINTERFACE);
        assert_eq!(read_u64_at(&mut engine, SCRATCH + 0x20), 0);
    }

    #[test]
    fn create_factory2_refuses_undocumented_flags() {
        let mut engine = test_engine();
        let mut state = test_state();
        let status = call(
            &mut engine,
            &mut state,
            "createdxgifactory2",
            &[0x80, SCRATCH, SCRATCH + 0x20],
        );
        assert_eq!(status, E_INVALIDARG);
        // The one documented flag is accepted.
        let status = call(
            &mut engine,
            &mut state,
            "createdxgifactory2",
            &[u64::from(DXGI_CREATE_FACTORY_DEBUG), 0, SCRATCH + 0x20],
        );
        assert_eq!(status, S_OK);
        assert_ne!(read_u64_at(&mut engine, SCRATCH + 0x20), 0);
    }

    #[test]
    fn factory_query_interface_answers_the_whole_version_ladder() {
        let mut engine = test_engine();
        let mut state = test_state();
        let factory = open_factory(&mut engine, &mut state);

        engine
            .mem_write(SCRATCH + 0x80, &IID_IDXGI_FACTORY7)
            .expect("write IID_IDXGIFactory7");
        let status = call(
            &mut engine,
            &mut state,
            "IDXGIFactory::Slot000",
            &[factory, SCRATCH + 0x80, SCRATCH + 0xA0],
        );
        assert_eq!(status, S_OK);
        assert_eq!(read_u64_at(&mut engine, SCRATCH + 0xA0), factory);

        engine
            .mem_write(SCRATCH + 0x80, &IID_IDXGI_SURFACE)
            .expect("write a foreign IID");
        let status = call(
            &mut engine,
            &mut state,
            "IDXGIFactory::Slot000",
            &[factory, SCRATCH + 0x80, SCRATCH + 0xA0],
        );
        assert_eq!(status, E_NOINTERFACE);
        assert_eq!(read_u64_at(&mut engine, SCRATCH + 0xA0), 0);
    }

    #[test]
    fn is_current_says_yes_and_feature_support_reports_tearing() {
        let mut engine = test_engine();
        let mut state = test_state();
        let factory = open_factory(&mut engine, &mut state);
        assert_eq!(
            call(&mut engine, &mut state, "IDXGIFactory::Slot013", &[factory]),
            1
        );
        let status = call(
            &mut engine,
            &mut state,
            "IDXGIFactory::Slot028",
            &[
                factory,
                u64::from(FEATURE_PRESENT_ALLOW_TEARING),
                SCRATCH,
                4,
            ],
        );
        assert_eq!(status, S_OK);
        assert_eq!(read_u32_at(&mut engine, SCRATCH), 1);
    }

    #[test]
    fn enum_adapters_answers_index_zero_only() {
        let mut engine = test_engine();
        let mut state = test_state();
        let factory = open_factory(&mut engine, &mut state);

        assert_ne!(open_adapter(&mut engine, &mut state, factory), 0);

        let status = call(
            &mut engine,
            &mut state,
            "IDXGIFactory::Slot007",
            &[factory, 1, SCRATCH + 0x40],
        );
        assert_eq!(status, DXGI_ERROR_NOT_FOUND);
        assert_eq!(read_u64_at(&mut engine, SCRATCH + 0x40), 0);
    }

    #[test]
    fn enum_adapter_by_luid_matches_the_wie_luid() {
        let mut engine = test_engine();
        let mut state = test_state();
        let factory = open_factory(&mut engine, &mut state);
        let ours = u64::from(ADAPTER_LUID_LOW) | (u64::from(ADAPTER_LUID_HIGH as u32) << 32);

        let status = call(
            &mut engine,
            &mut state,
            "IDXGIFactory::Slot026",
            &[factory, ours, 0, SCRATCH + 0x40],
        );
        assert_eq!(status, S_OK);
        assert_ne!(read_u64_at(&mut engine, SCRATCH + 0x40), 0);

        let status = call(
            &mut engine,
            &mut state,
            "IDXGIFactory::Slot026",
            &[factory, ours ^ 1, 0, SCRATCH + 0x40],
        );
        assert_eq!(status, DXGI_ERROR_NOT_FOUND);
        assert_eq!(read_u64_at(&mut engine, SCRATCH + 0x40), 0);
    }

    #[test]
    fn window_association_round_trips() {
        let mut engine = test_engine();
        let mut state = test_state();
        let factory = open_factory(&mut engine, &mut state);
        let status = call(
            &mut engine,
            &mut state,
            "IDXGIFactory::Slot008",
            &[factory, 0x1234, 0x1],
        );
        assert_eq!(status, S_OK);
        let status = call(
            &mut engine,
            &mut state,
            "IDXGIFactory::Slot009",
            &[factory, SCRATCH],
        );
        assert_eq!(status, S_OK);
        assert_eq!(read_u64_at(&mut engine, SCRATCH), 0x1234);
    }

    #[test]
    fn adapter_desc_reports_apple_vendor_and_a_stable_luid() {
        // The encoder is exercised against synthetic metadata so the test never
        // creates a Metal device; `adapter_info` only supplies the numbers.
        let mut engine = test_engine();
        let info = AdapterInfo {
            name: "Test Adapter".to_owned(),
            dedicated_video_memory: 0x1000,
            shared_system_memory: 0x2000,
        };
        write_adapter_desc_fields(&mut engine, SCRATCH, &info, AdapterDescKind::Preemption)
            .expect("write DXGI_ADAPTER_DESC2");

        let expected_name: Vec<u8> = "Test Adapter\0"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(
            read_bytes_at(&mut engine, SCRATCH, expected_name.len()),
            expected_name
        );
        assert_eq!(
            read_u32_at(&mut engine, SCRATCH + ADAPTER_DESC_VENDOR_ID),
            APPLE_VENDOR_ID
        );
        assert_eq!(
            read_u32_at(&mut engine, SCRATCH + ADAPTER_DESC_DEVICE_ID),
            APPLE_DEVICE_ID
        );
        assert_eq!(
            read_u64_at(&mut engine, SCRATCH + ADAPTER_DESC_DEDICATED_VIDEO_MEMORY),
            0x1000
        );
        assert_eq!(
            read_u64_at(&mut engine, SCRATCH + ADAPTER_DESC_DEDICATED_SYSTEM_MEMORY),
            0
        );
        assert_eq!(
            read_u64_at(&mut engine, SCRATCH + ADAPTER_DESC_SHARED_SYSTEM_MEMORY),
            0x2000
        );
        assert_eq!(
            read_u32_at(&mut engine, SCRATCH + ADAPTER_DESC_LUID),
            ADAPTER_LUID_LOW
        );
        assert_eq!(
            read_u32_at(&mut engine, SCRATCH + ADAPTER_DESC_LUID + 4),
            ADAPTER_LUID_HIGH as u32
        );
        assert_eq!(
            read_u32_at(&mut engine, SCRATCH + ADAPTER_DESC_FLAGS),
            ADAPTER_FLAG_NONE
        );
        // The last field's end is the struct's size: a guest indexes past these
        // offsets with its own `sizeof` arithmetic.
        assert_eq!(
            ADAPTER_DESC_LUID + 8,
            304,
            "DXGI_ADAPTER_DESC ends at AdapterLuid"
        );
        assert_eq!(
            ADAPTER_DESC_COMPUTE_PREEMPTION + 4,
            316,
            "DXGI_ADAPTER_DESC2 ends at ComputePreemptionGranularity"
        );
    }

    #[test]
    fn adapter_enum_outputs_answers_index_zero_only() {
        let mut engine = test_engine();
        let mut state = test_state();
        let factory = open_factory(&mut engine, &mut state);
        let adapter = open_adapter(&mut engine, &mut state, factory);

        assert_ne!(open_output(&mut engine, &mut state, adapter), 0);

        let status = call(
            &mut engine,
            &mut state,
            "IDXGIAdapter::Slot007",
            &[adapter, 1, SCRATCH + 0x60],
        );
        assert_eq!(status, DXGI_ERROR_NOT_FOUND);
        assert_eq!(read_u64_at(&mut engine, SCRATCH + 0x60), 0);
    }

    #[test]
    fn check_interface_support_reports_no_d3d9_driver() {
        let mut engine = test_engine();
        let mut state = test_state();
        let factory = open_factory(&mut engine, &mut state);
        let adapter = open_adapter(&mut engine, &mut state, factory);
        let status = call(
            &mut engine,
            &mut state,
            "IDXGIAdapter::Slot009",
            &[adapter, SCRATCH, SCRATCH + 0x40],
        );
        assert_eq!(status, DXGI_ERROR_UNSUPPORTED);
    }

    #[test]
    fn check_interface_support_reports_the_umd_version_for_idxgidevice() {
        let mut engine = test_engine();
        let mut state = test_state();
        let factory = open_factory(&mut engine, &mut state);
        let adapter = open_adapter(&mut engine, &mut state, factory);

        // The DXGI 1.1 form of the query, which is the one ANGLE's
        // `populateRenderer11DeviceCaps` asks; its failure is the
        // "Error querying driver version from DXGI Adapter" that refuses
        // `eglInitialize`.
        engine
            .mem_write(SCRATCH, &IID_IDXGI_DEVICE)
            .expect("write IID_IDXGIDevice");
        let status = call(
            &mut engine,
            &mut state,
            "IDXGIAdapter::Slot009",
            &[adapter, SCRATCH, SCRATCH + 0x40],
        );
        assert_eq!(status, S_OK);
        let version = read_u64_at(&mut engine, SCRATCH + 0x40);
        assert_ne!(version, 0);
        assert_eq!(version >> 48, 31, "major version of the reported UMD");

        // A null output pointer is a caller bug, not a supported query.
        let status = call(
            &mut engine,
            &mut state,
            "IDXGIAdapter::Slot009",
            &[adapter, SCRATCH, 0],
        );
        assert_eq!(status, E_POINTER);
    }

    #[test]
    fn an_adapter_parent_is_the_factory_that_enumerated_it() {
        let mut engine = test_engine();
        let mut state = test_state();
        let factory = open_factory(&mut engine, &mut state);
        let adapter = open_adapter(&mut engine, &mut state, factory);

        // ANGLE reads the factory back off the adapter rather than recreating
        // it, and refuses `eglInitialize` with "Could not create DXGI factory"
        // when the parent query fails.
        engine
            .mem_write(SCRATCH, &IID_IDXGI_FACTORY)
            .expect("write IID_IDXGIFactory");
        let status = call(
            &mut engine,
            &mut state,
            "IDXGIAdapter::Slot006",
            &[adapter, SCRATCH, SCRATCH + 0x40],
        );
        assert_eq!(status, S_OK);
        let parent = read_u64_at(&mut engine, SCRATCH + 0x40);
        assert_ne!(parent, 0);
        // It is a working factory, not an opaque token.
        engine
            .mem_write(SCRATCH + 0x80, &IID_IDXGI_FACTORY)
            .expect("write IID_IDXGIFactory");
        let status = call(
            &mut engine,
            &mut state,
            "IDXGIFactory::Slot000",
            &[parent, SCRATCH + 0x80, SCRATCH + 0xA0],
        );
        assert_eq!(status, S_OK);
        assert_eq!(read_u64_at(&mut engine, SCRATCH + 0xA0), parent);

        // An IID no factory version answers is refused, and the out pointer is
        // cleared so the guest cannot read a stale handle.
        engine
            .mem_write(SCRATCH, &IID_IDXGI_SURFACE)
            .expect("write a foreign IID");
        let status = call(
            &mut engine,
            &mut state,
            "IDXGIAdapter::Slot006",
            &[adapter, SCRATCH, SCRATCH + 0x40],
        );
        assert_eq!(status, E_NOINTERFACE);
        assert_eq!(read_u64_at(&mut engine, SCRATCH + 0x40), 0);
    }

    #[test]
    fn output_desc_reports_the_primary_display() {
        let mut engine = test_engine();
        let mut state = test_state();
        let factory = open_factory(&mut engine, &mut state);
        let adapter = open_adapter(&mut engine, &mut state, factory);
        let output = open_output(&mut engine, &mut state, adapter);

        let desc = SCRATCH + 0x100;
        let status = call(
            &mut engine,
            &mut state,
            "IDXGIOutput::Slot007",
            &[output, desc],
        );
        assert_eq!(status, S_OK);
        let name: Vec<u8> = OUTPUT_DEVICE_NAME
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(
            read_bytes_at(&mut engine, desc, name.len()),
            name,
            "DeviceName must read the primary display's GDI name"
        );
        assert_eq!(read_u32_at(&mut engine, desc + OUTPUT_DESC_RECT), 0);
        assert_eq!(read_u32_at(&mut engine, desc + OUTPUT_DESC_RECT + 4), 0);
        assert_eq!(
            read_u32_at(&mut engine, desc + OUTPUT_DESC_RECT + 8),
            DESKTOP_WIDTH
        );
        assert_eq!(
            read_u32_at(&mut engine, desc + OUTPUT_DESC_RECT + 12),
            DESKTOP_HEIGHT
        );
        assert_eq!(
            read_u32_at(&mut engine, desc + OUTPUT_DESC_ATTACHED_TO_DESKTOP),
            1
        );
        assert_eq!(
            read_u32_at(&mut engine, desc + OUTPUT_DESC_ROTATION),
            ROTATION_IDENTITY
        );
        let monitor = read_bytes_at(&mut engine, desc + OUTPUT_DESC_MONITOR, 8);
        assert_eq!(monitor, crate::user32::FAKE_MONITOR_HANDLE.to_le_bytes());
    }

    #[test]
    fn display_mode_list_is_a_two_pass_count_then_entries() {
        let mut engine = test_engine();
        let mut state = test_state();
        let factory = open_factory(&mut engine, &mut state);
        let adapter = open_adapter(&mut engine, &mut state, factory);
        let output = open_output(&mut engine, &mut state, adapter);
        let count_ptr = SCRATCH + 0x140;
        let entries = SCRATCH + 0x200;

        // Pass one: no array, count only.
        engine
            .mem_write(count_ptr, &0_u32.to_le_bytes())
            .expect("seed the count");
        let status = call(
            &mut engine,
            &mut state,
            "IDXGIOutput::Slot008",
            &[output, u64::from(FORMAT_UNKNOWN), 0, count_ptr, 0],
        );
        assert_eq!(status, S_OK);
        assert_eq!(
            read_u32_at(&mut engine, count_ptr),
            DISPLAY_MODE_DIMENSIONS.len() as u32
        );

        // Pass two: the guest says how much room it has, WIE fills it.
        engine
            .mem_write(count_ptr, &3_u32.to_le_bytes())
            .expect("seed the capacity");
        let status = call(
            &mut engine,
            &mut state,
            "IDXGIOutput::Slot008",
            &[output, u64::from(FORMAT_UNKNOWN), 0, count_ptr, entries],
        );
        assert_eq!(status, S_OK);
        assert_eq!(read_u32_at(&mut engine, count_ptr), 3);
        for (index, (width, height)) in DISPLAY_MODE_DIMENSIONS.iter().enumerate() {
            let entry = entries + (index as u64) * MODE_DESC_SIZE;
            assert_eq!(read_u32_at(&mut engine, entry + MODE_WIDTH), *width);
            assert_eq!(read_u32_at(&mut engine, entry + MODE_HEIGHT), *height);
            assert_eq!(
                read_u32_at(&mut engine, entry + MODE_REFRESH_NUMERATOR_OFFSET),
                MODE_REFRESH_NUMERATOR
            );
            assert_eq!(
                read_u32_at(&mut engine, entry + MODE_REFRESH_DENOMINATOR_OFFSET),
                MODE_REFRESH_DENOMINATOR
            );
            assert_eq!(
                read_u32_at(&mut engine, entry + MODE_FORMAT),
                FORMAT_R8G8B8A8_UNORM,
                "an UNKNOWN request must report the render-target format"
            );
        }

        // A smaller capacity truncates rather than overrunning the guest array.
        engine
            .mem_write(count_ptr, &1_u32.to_le_bytes())
            .expect("seed a one-entry capacity");
        let status = call(
            &mut engine,
            &mut state,
            "IDXGIOutput::Slot008",
            &[output, u64::from(FORMAT_UNKNOWN), 0, count_ptr, entries],
        );
        assert_eq!(status, S_OK);
        assert_eq!(read_u32_at(&mut engine, count_ptr), 1);
    }

    #[test]
    fn closest_mode_snaps_to_the_nearest_listed_mode() {
        assert_eq!(nearest_mode(1920), (1920, 1080));
        assert_eq!(nearest_mode(1300), (1280, 720));
        assert_eq!(nearest_mode(1000), (800, 600));
        assert_eq!(nearest_mode(400), (800, 600));
        assert_eq!(nearest_mode(3840), (1920, 1080));

        let mut engine = test_engine();
        let mut state = test_state();
        // A 1300x700 request at 50 Hz.
        let wanted = SCRATCH + 0x240;
        let out = SCRATCH + 0x280;
        engine
            .mem_write(wanted + MODE_WIDTH, &1300_u32.to_le_bytes())
            .expect("write the requested width");
        engine
            .mem_write(wanted + MODE_HEIGHT, &700_u32.to_le_bytes())
            .expect("write the requested height");
        engine
            .mem_write(
                wanted + MODE_REFRESH_NUMERATOR_OFFSET,
                &50_u32.to_le_bytes(),
            )
            .expect("write the requested refresh");
        engine
            .mem_write(
                wanted + MODE_REFRESH_DENOMINATOR_OFFSET,
                &1_u32.to_le_bytes(),
            )
            .expect("write the requested refresh denominator");
        let status = call(
            &mut engine,
            &mut state,
            "IDXGIOutput::Slot009",
            &[0, wanted, out, 0],
        );
        assert_eq!(status, S_OK);
        assert_eq!(read_u32_at(&mut engine, out + MODE_WIDTH), 1280);
        assert_eq!(read_u32_at(&mut engine, out + MODE_HEIGHT), 720);
        assert_eq!(
            read_u32_at(&mut engine, out + MODE_REFRESH_NUMERATOR_OFFSET),
            50,
            "the guest's refresh rate is kept, not overridden"
        );
        assert_eq!(
            read_u32_at(&mut engine, out + MODE_FORMAT),
            FORMAT_R8G8B8A8_UNORM
        );
    }

    #[test]
    fn wait_for_vblank_parks_and_ownership_is_free() {
        let mut engine = test_engine();
        let mut state = test_state();
        let mut ctx = HandlerContext::new(&mut engine, test_environment(), &mut state);
        let parked = dispatch_dxgi(&mut ctx, "IDXGIOutput::Slot010").expect_err("a park");
        assert!(matches!(
            parked.downcast_ref(),
            Some(crate::WinApiControlSignal::HostPark {
                reason: crate::HostParkReason::VBlank
            })
        ));
        for slot in ["IDXGIOutput::Slot011", "IDXGIOutput::Slot012"] {
            assert_eq!(call(&mut engine, &mut state, slot, &[0]), S_OK);
        }
    }

    #[test]
    fn swap_chain_records_the_creation_desc() {
        let mut engine = test_engine();
        let mut state = test_state();
        let chain = open_swap_chain(&mut engine, &mut state);
        assert_ne!(chain, 0);

        let desc = SCRATCH + 0x500;
        let status = call(
            &mut engine,
            &mut state,
            "IDXGISwapChain::Slot012",
            &[chain, desc],
        );
        assert_eq!(status, S_OK);
        assert_eq!(read_u32_at(&mut engine, desc + SWAP_CHAIN_DESC_WIDTH), 64);
        assert_eq!(read_u32_at(&mut engine, desc + SWAP_CHAIN_DESC_HEIGHT), 64);
        assert_eq!(
            read_u32_at(&mut engine, desc + SWAP_CHAIN_DESC_FORMAT),
            FORMAT_R8G8B8A8_UNORM
        );
        assert_eq!(
            read_u32_at(&mut engine, desc + SWAP_CHAIN_DESC_BUFFER_COUNT),
            2
        );
        assert_eq!(
            read_u64_at(&mut engine, desc + SWAP_CHAIN_DESC_OUTPUT_WINDOW),
            0xCAFE
        );
        assert_eq!(read_u32_at(&mut engine, desc + SWAP_CHAIN_DESC_WINDOWED), 1);

        // GetDesc1 agrees on the fields it shares.
        let desc1 = SCRATCH + 0x540;
        let status = call(
            &mut engine,
            &mut state,
            "IDXGISwapChain::Slot018",
            &[chain, desc1],
        );
        assert_eq!(status, S_OK);
        assert_eq!(read_u32_at(&mut engine, desc1 + SWAP_CHAIN_DESC1_WIDTH), 64);
        assert_eq!(
            read_u32_at(&mut engine, desc1 + SWAP_CHAIN_DESC1_BUFFER_COUNT),
            2
        );
        assert_eq!(
            read_u32_at(&mut engine, desc1 + SWAP_CHAIN_DESC1_SAMPLE_COUNT),
            1
        );
    }

    #[test]
    fn present_counts_and_fullscreen_state_round_trips() {
        let mut engine = test_engine();
        let mut state = test_state();
        let chain = open_swap_chain(&mut engine, &mut state);

        for _ in 0..3 {
            assert_eq!(
                call(
                    &mut engine,
                    &mut state,
                    "IDXGISwapChain::Slot008",
                    &[chain, 0, 0]
                ),
                S_OK
            );
        }
        // Present1 counts on the same counter.
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDXGISwapChain::Slot022",
                &[chain, 0, 0, 0]
            ),
            S_OK
        );
        let status = call(
            &mut engine,
            &mut state,
            "IDXGISwapChain::Slot017",
            &[chain, SCRATCH + 0x80],
        );
        assert_eq!(status, S_OK);
        assert_eq!(read_u32_at(&mut engine, SCRATCH + 0x80), 4);

        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "IDXGISwapChain::Slot010",
                &[chain, 1, 0]
            ),
            S_OK
        );
        let status = call(
            &mut engine,
            &mut state,
            "IDXGISwapChain::Slot011",
            &[chain, SCRATCH + 0x84, SCRATCH + 0x88],
        );
        assert_eq!(status, S_OK);
        assert_eq!(read_u32_at(&mut engine, SCRATCH + 0x84), 1);
        assert_eq!(read_u64_at(&mut engine, SCRATCH + 0x88), 0);
    }

    #[test]
    fn resize_buffers_keeps_the_count_when_given_zero() {
        let mut engine = test_engine();
        let mut state = test_state();
        let chain = open_swap_chain(&mut engine, &mut state);
        let desc = SCRATCH + 0x500;

        // PPSSPP resizes with a count of zero. The chain was made with two.
        for (count, kept) in [(0, 2), (3, 3), (0, 3)] {
            let resize = [chain, count, 128, 96, u64::from(FORMAT_UNKNOWN), 0];
            let status = call(&mut engine, &mut state, "IDXGISwapChain::Slot013", &resize);
            assert_eq!(status, S_OK);
            call(
                &mut engine,
                &mut state,
                "IDXGISwapChain::Slot012",
                &[chain, desc],
            );
            for (field, value) in [
                (SWAP_CHAIN_DESC_WIDTH, 128),
                (SWAP_CHAIN_DESC_HEIGHT, 96),
                (SWAP_CHAIN_DESC_BUFFER_COUNT, kept),
            ] {
                assert_eq!(read_u32_at(&mut engine, desc + field), value);
            }
        }
    }

    #[test]
    fn get_buffer_hands_out_a_surface_and_checks_the_index() {
        let mut engine = test_engine();
        let mut state = test_state();
        let chain = open_swap_chain(&mut engine, &mut state);

        engine
            .mem_write(SCRATCH + 0x300, &IID_IDXGI_SURFACE)
            .expect("write IID_IDXGISurface");
        let status = call(
            &mut engine,
            &mut state,
            "IDXGISwapChain::Slot009",
            &[chain, 1, SCRATCH + 0x300, SCRATCH + 0x78],
        );
        assert_eq!(status, S_OK);
        let surface = read_u64_at(&mut engine, SCRATCH + 0x78);
        assert_ne!(surface, 0);

        // Buffer 2 does not exist on a two-buffer chain.
        let status = call(
            &mut engine,
            &mut state,
            "IDXGISwapChain::Slot009",
            &[chain, 2, 0, SCRATCH + 0x78],
        );
        assert_eq!(status, DXGI_ERROR_INVALID_CALL);

        let desc = SCRATCH + 0x5C0;
        let status = call(
            &mut engine,
            &mut state,
            "IDXGISurface::Slot008",
            &[surface, desc],
        );
        assert_eq!(status, S_OK);
        assert_eq!(
            read_u32_at(&mut engine, desc + SURFACE_DESC_FORMAT),
            FORMAT_R8G8B8A8_UNORM
        );
        assert_eq!(read_u32_at(&mut engine, desc + SURFACE_DESC_WIDTH), 64);
        assert_eq!(read_u32_at(&mut engine, desc + SURFACE_DESC_HEIGHT), 64);
        assert_eq!(
            read_u32_at(&mut engine, desc + SURFACE_DESC_SAMPLE_COUNT),
            1
        );
    }

    #[test]
    fn surface_map_returns_a_pitch_and_a_guest_buffer() {
        let mut engine = test_engine();
        let mut state = test_state();
        let chain = open_swap_chain(&mut engine, &mut state);
        call(
            &mut engine,
            &mut state,
            "IDXGISwapChain::Slot009",
            &[chain, 0, 0, SCRATCH + 0x78],
        );
        let surface = read_u64_at(&mut engine, SCRATCH + 0x78);

        let mapped = SCRATCH + 0x5E0;
        let status = call(
            &mut engine,
            &mut state,
            "IDXGISurface::Slot009",
            &[surface, mapped, 0],
        );
        assert_eq!(status, S_OK);
        assert_eq!(
            read_u32_at(&mut engine, mapped + MAPPED_RECT_PITCH),
            64 * 4,
            "a 64-pixel row is 256 bytes of RGBA"
        );
        let bits = read_u64_at(&mut engine, mapped + MAPPED_RECT_BITS);
        assert_ne!(bits, 0);
        // The block is guest-readable and starts zeroed.
        assert_eq!(read_bytes_at(&mut engine, bits, 16), vec![0_u8; 16]);

        // A second map re-hands the same block rather than leaking a new one.
        let again = SCRATCH + 0x600;
        let status = call(
            &mut engine,
            &mut state,
            "IDXGISurface::Slot009",
            &[surface, again, 0],
        );
        assert_eq!(status, S_OK);
        assert_eq!(read_u64_at(&mut engine, again + MAPPED_RECT_BITS), bits);

        assert_eq!(
            call(&mut engine, &mut state, "IDXGISurface::Slot010", &[surface]),
            S_OK
        );
    }

    #[test]
    fn release_drops_the_swap_chain_record() {
        let mut engine = test_engine();
        let mut state = test_state();
        let chain = open_swap_chain(&mut engine, &mut state);
        assert!(state.dxgi().swap_chains.contains_key(&chain));
        // Refcount 1 -> 0 releases the object and its record.
        assert_eq!(
            call(&mut engine, &mut state, "IDXGISwapChain::Slot002", &[chain]),
            0
        );
        assert!(!state.dxgi().swap_chains.contains_key(&chain));
        // A call into the released object is refused, not served from stale state.
        let status = call(
            &mut engine,
            &mut state,
            "IDXGISwapChain::Slot012",
            &[chain, SCRATCH + 0x500],
        );
        assert_eq!(status, DXGI_ERROR_INVALID_CALL);
    }

    #[test]
    fn debug_interface_is_absent_and_removal_support_succeeds() {
        let mut engine = test_engine();
        let mut state = test_state();
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "dxgigetdebuginterface",
                &[0, SCRATCH + 0x20]
            ),
            E_NOINTERFACE
        );
        assert_eq!(read_u64_at(&mut engine, SCRATCH + 0x20), 0);
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "dxgigetdebuginterface1",
                &[0, 0, SCRATCH + 0x20]
            ),
            E_NOINTERFACE
        );
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                "dxgideclareadapterremovalsupport",
                &[]
            ),
            S_OK
        );
    }

    /// Dispatch a `d2d1.dll` slot with `args` in the integer registers, the way
    /// a guest reaches a Direct2D target it made over a DXGI surface.
    fn call_d2d(engine: &mut IcedCpu, state: &mut WinApiState, name: &str, args: &[u64]) -> u64 {
        let register = |index: usize| args.get(index).copied().unwrap_or(0);
        engine.write_rcx(register(0)).expect("write rcx");
        engine.write_rdx(register(1)).expect("write rdx");
        engine.write_r8(register(2)).expect("write r8");
        engine.write_r9(register(3)).expect("write r9");
        engine.write_rsp(STACK_TOP).expect("reset rsp");
        engine
            .mem_write(STACK_TOP, &0_u64.to_le_bytes())
            .expect("write return address");
        crate::d2d1::dispatch_d2d1(
            &mut HandlerContext::new(engine, test_environment(), state),
            name,
        )
        .expect("dispatch")
        .expect("handler")
        .return_value
    }

    /// Dispatch a `d3d11.dll` slot — the texture's `QueryInterface`, which no
    /// DXGI name reaches.
    fn call_d3d11(engine: &mut IcedCpu, state: &mut WinApiState, name: &str, args: &[u64]) -> u64 {
        let register = |index: usize| args.get(index).copied().unwrap_or(0);
        engine.write_rcx(register(0)).expect("write rcx");
        engine.write_rdx(register(1)).expect("write rdx");
        engine.write_r8(register(2)).expect("write r8");
        engine.write_r9(register(3)).expect("write r9");
        engine.write_rsp(STACK_TOP).expect("reset rsp");
        engine
            .mem_write(STACK_TOP, &0_u64.to_le_bytes())
            .expect("write return address");
        crate::d3d11::dispatch_d3d11(
            &mut HandlerContext::new(engine, test_environment(), state),
            name,
        )
        .expect("dispatch")
        .expect("handler")
        .return_value
    }

    /// The colour of one texel of a target's newest frame, as `0xRRGGBB`.
    fn presented_pixel(target: &crate::gpu::RenderTarget, x: usize, y: usize) -> Option<u32> {
        let pixels = target.readback()?;
        let width = usize::try_from(target.width()).ok()?;
        pixels.get(y.checked_mul(width)?.checked_add(x)?).copied()
    }

    #[test]
    fn a_backbuffer_texture_answers_query_interface_for_idxgisurface() {
        if crate::gpu::shared_gpu().is_none() {
            // Without a Metal device `GetBuffer` has no target to build the
            // texture over, and there is no texture to query.
            return;
        }
        let mut engine = test_engine();
        let mut state = test_state();
        let chain = open_swap_chain(&mut engine, &mut state);

        engine
            .mem_write(SCRATCH + 0x300, &IID_ID3D11_TEXTURE2D)
            .expect("write IID_ID3D11Texture2D");
        let status = call(
            &mut engine,
            &mut state,
            "IDXGISwapChain::Slot009",
            &[chain, 0, SCRATCH + 0x300, SCRATCH + 0x78],
        );
        assert_eq!(status, S_OK, "GetBuffer(ID3D11Texture2D) must succeed");
        let texture = read_u64_at(&mut engine, SCRATCH + 0x78);
        assert_ne!(texture, 0);

        let name = format!("ID3D11_{:04X}::Slot000", crate::d3d11::IFACE_TEXTURE_2D);
        engine
            .mem_write(SCRATCH + 0x320, &IID_IDXGI_SURFACE)
            .expect("write IID_IDXGISurface");
        let status = call_d3d11(
            &mut engine,
            &mut state,
            &name,
            &[texture, SCRATCH + 0x320, SCRATCH + 0x340],
        );
        assert_eq!(status, S_OK, "a back buffer texture is a DXGI surface");
        let surface = read_u64_at(&mut engine, SCRATCH + 0x340);
        let record = state.dxgi().surface(surface).expect("a surface record");
        assert_eq!((record.width, record.height), (64, 64));
        assert_eq!(record.chain, chain, "the surface is the chain's own");
        assert_eq!(record.buffer, 0, "and buffer 0's");
    }

    #[test]
    fn a_direct2d_target_over_a_backbuffer_surface_reaches_the_chain() {
        if crate::gpu::shared_gpu().is_none() {
            return;
        }
        let mut engine = test_engine();
        let mut state = test_state();
        let chain = open_swap_chain(&mut engine, &mut state);

        // The real-app path: GetBuffer asks for the texture, the texture answers
        // `IDXGISurface`, and Direct2D draws into that surface.
        engine
            .mem_write(SCRATCH + 0x300, &IID_ID3D11_TEXTURE2D)
            .expect("write IID_ID3D11Texture2D");
        call(
            &mut engine,
            &mut state,
            "IDXGISwapChain::Slot009",
            &[chain, 0, SCRATCH + 0x300, SCRATCH + 0x78],
        );
        let texture = read_u64_at(&mut engine, SCRATCH + 0x78);
        let name = format!("ID3D11_{:04X}::Slot000", crate::d3d11::IFACE_TEXTURE_2D);
        engine
            .mem_write(SCRATCH + 0x320, &IID_IDXGI_SURFACE)
            .expect("write IID_IDXGISurface");
        call_d3d11(
            &mut engine,
            &mut state,
            &name,
            &[texture, SCRATCH + 0x320, SCRATCH + 0x340],
        );
        let surface = read_u64_at(&mut engine, SCRATCH + 0x340);
        assert_ne!(surface, 0, "the texture answers IDXGISurface");

        let factory_slot = format!("ID2D1_{:04X}::Slot015", crate::d2d1::IFACE_FACTORY);
        let status = call_d2d(
            &mut engine,
            &mut state,
            &factory_slot,
            &[0xD2D, surface, 0, SCRATCH + 0x360],
        );
        assert_eq!(status, S_OK, "CreateDxgiSurfaceRenderTarget must succeed");
        let target = read_u64_at(&mut engine, SCRATCH + 0x360);
        assert_ne!(target, 0);

        // Clear it to opaque red, which is the whole frame.
        let target_slot = |slot: u8| {
            format!(
                "ID2D1_{:04X}::Slot{slot:03}",
                crate::d2d1::IFACE_DXGI_SURFACE_RENDER_TARGET
            )
        };
        call_d2d(&mut engine, &mut state, &target_slot(48), &[target]);
        let mut colour = [0_u8; 16];
        for (index, value) in [1.0_f32, 0.0, 0.0, 1.0].iter().enumerate() {
            colour[index * 4..index * 4 + 4].copy_from_slice(&value.to_le_bytes());
        }
        engine
            .mem_write(SCRATCH + 0x380, &colour)
            .expect("write D2D1_COLOR_F");
        call_d2d(
            &mut engine,
            &mut state,
            &target_slot(47),
            &[target, SCRATCH + 0x380],
        );
        let status = call_d2d(&mut engine, &mut state, &target_slot(49), &[target]);
        assert_eq!(status, S_OK, "EndDraw succeeds");

        // The frame is in the chain's target, so the next `Present` publishes it.
        let chain_target = ensure_target(&mut state, chain).expect("the chain's target");
        assert_eq!(
            presented_pixel(&chain_target, 32, 32),
            Some(0x00FF_0000),
            "the chain's back buffer holds what Direct2D drew"
        );
    }

    #[test]
    fn unknown_slot_and_unknown_export_are_not_claimed() {
        let mut engine = test_engine();
        let mut state = test_state();
        assert_eq!(
            call(&mut engine, &mut state, "IDXGIFactory::Slot031", &[0]),
            E_NOTIMPL
        );
        let result = dispatch_dxgi(
            &mut HandlerContext::new(&mut engine, test_environment(), &mut state),
            "dxgimadeup",
        )
        .expect("dispatch");
        assert!(result.is_none(), "an unknown export must not be claimed");
    }
}
