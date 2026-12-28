//! `GDI32.dll!D3DKMT*` — the kernel-mode thunks Wine's `wined3d`, `ddraw` and
//! `d3d8` reach through gdi32 to identify the display adapter, take exclusive
//! ownership of a video-present source, and wrap a block of guest memory in a
//! DC.
//!
//! On Windows every one of these is a one-line forward into `win32u`'s
//! `NtGdiDdDDI*` entry point (`dlls/gdi32/gdi32.spec` lists them as
//! `win32u.NtGdiDdDDI…` rows), and WIE keeps that split where it can: the
//! entry points [`crate::win32u`] already carries — `OpenAdapterFromLuid`,
//! `CloseAdapter`, `CreateDevice`, `DestroyDevice` — are forwarded to it
//! untouched, because the Win32 thunk and the NT entry point share one
//! argument and one descriptor layout. The six the win32u module does not
//! carry yet (`OpenAdapterFromGdiDisplayName`, `QueryVideoMemoryInfo`,
//! `SetVidPnSourceOwner`, `Escape`, `CreateDCFromMemory`,
//! `DestroyDCFromMemory`) are implemented here, beside the thunks that call
//! them, so a future `win32u` row can forward to these without moving state.
//!
//! # Identity
//!
//! WIE exposes exactly one adapter — the host's Metal device — and this module
//! reports the identity every other module reports: LUID `{LowPart:
//! 0x0001_0001, HighPart: 0}`, adapter handle 1, device handle 2, and one
//! video-present source (the desktop, id 0). That is the same LUID `dxgi`,
//! `dxcore` and `d3d12` hand out, which is what makes
//! `D3DKMTOpenAdapterFromLuid`, `IDXGIFactory4::EnumAdapterByLuid` and
//! `DXCoreCreateAdapterByLuid` answer the same adapter.
//!
//! # Struct layouts
//!
//! Every offset below is from the WDK's `d3dkmthk.h` as Wine 11 publishes it
//! (`include/ddk/d3dkmthk.h`), with x64 alignment: a `LUID` that follows a
//! `D3DKMT_HANDLE` starts four bytes on, and a pointer that follows two `UINT`s
//! starts at the next multiple of eight. Each constant names the field it
//! addresses, so a layout question is answerable without re-deriving a struct.

use std::sync::Mutex;

use anyhow::{Context, Result};

use crate::gdi32::state::{DcKind, DibSection};
use crate::guest_memory::{checked_address, read_u32, read_u64, write_u32, write_u64};
use crate::guest_string::read_utf16_lossy;
use crate::handles::Hdc;
use crate::{HandlerContext, WinApiHandlerResult};

// ── Status codes (ntstatus.h) ───────────────────────────────────────────────

/// `STATUS_SUCCESS` — the only success value any of these returns.
const STATUS_SUCCESS: u64 = 0;
/// `STATUS_UNSUCCESSFUL` — what `gdi32!D3DKMTOpenAdapterFromGdiDisplayName`
/// returns for a NULL descriptor (it is the gdi32 wrapper's own answer, not the
/// kernel's).
const STATUS_UNSUCCESSFUL: u64 = 0xC000_0001;
/// `STATUS_INVALID_PARAMETER` — a descriptor field outside what WIE models.
const STATUS_INVALID_PARAMETER: u64 = 0xC000_000D;
/// `STATUS_NOT_SUPPORTED` — no driver-private escape answers this type.
const STATUS_NOT_SUPPORTED: u64 = 0xC000_00BB;
/// `STATUS_GRAPHICS_VIDPN_SOURCE_IN_USE` — another owner already holds the
/// source exclusively. `wined3d` maps it to
/// `DXGI_ERROR_NOT_CURRENTLY_AVAILABLE`.
const STATUS_GRAPHICS_VIDPN_SOURCE_IN_USE: u64 = 0xC01E_0342;

// ── Adapter identity (shared with dxgi / dxcore / win32u) ──────────────────

/// The adapter handle every enumeration reports.
const ADAPTER_HANDLE: u32 = 1;
/// The device handle a successful `CreateDevice` reports.
const DEVICE_HANDLE: u32 = 2;
/// `LUID::LowPart` of the reported adapter — a stable, non-zero identifier.
const ADAPTER_LUID_LOW: u32 = 0x0001_0001;
/// `LUID::HighPart` of the reported adapter.
const ADAPTER_LUID_HIGH: u32 = 0;
/// The single video-present source the adapter drives: the desktop.
const PRESENT_SOURCE_ID: u32 = 0;
/// How many present sources the adapter drives.
const PRESENT_SOURCE_COUNT: u32 = 1;

/// The device name `USER32!EnumDisplayDevicesW` reports for the primary
/// display (`display.rs`), which is what `wined3d_get_primary_display` passes
/// back into `D3DKMTOpenAdapterFromGdiDisplayName`.
const PRIMARY_DISPLAY_NAME: &str = "\\\\.\\DISPLAY1";

/// The memory budget reported when no Metal device is available: 4 GiB.
const FALLBACK_ADAPTER_MEMORY: u64 = 4 * 1024 * 1024 * 1024;

// ── D3DKMT enum values ─────────────────────────────────────────────────────

/// `D3DKMT_VIDPNSOURCEOWNER_UNOWNED` — release the source.
const VIDPNSOURCEOWNER_UNOWNED: u32 = 0;
/// `D3DKMT_VIDPNSOURCEOWNER_SHARED` — shared ownership.
const VIDPNSOURCEOWNER_SHARED: u32 = 1;
/// `D3DKMT_VIDPNSOURCEOWNER_EXCLUSIVE` — exclusive, content, ownership.
const VIDPNSOURCEOWNER_EXCLUSIVE: u32 = 2;
/// `D3DKMT_VIDPNSOURCEOWNER_EXCLUSIVEGDI` — exclusive GDI ownership.
const VIDPNSOURCEOWNER_EXCLUSIVEGDI: u32 = 3;
/// `D3DKMT_VIDPNSOURCEOWNER_EMULATED` — emulated exclusive ownership.
const VIDPNSOURCEOWNER_EMULATED: u32 = 4;

/// `D3DKMT_MEMORY_SEGMENT_GROUP_LOCAL` — device-local memory.
const MEMORY_SEGMENT_GROUP_LOCAL: u32 = 0;
/// `D3DKMT_MEMORY_SEGMENT_GROUP_NON_LOCAL` — host memory.
const MEMORY_SEGMENT_GROUP_NON_LOCAL: u32 = 1;

/// `D3DKMT_ESCAPE_SET_PRESENT_RECT_WINE` — the Wii… Wine-specific escape
/// `wined3d` sends to tell the driver which rectangle it presents into.
const D3DKMT_ESCAPE_SET_PRESENT_RECT_WINE: u32 = 0x8000_0001;

/// `sizeof(RECT)` — the private payload `SET_PRESENT_RECT_WINE` carries.
const RECT_BYTE_LEN: u32 = 16;

// ── D3DDDIFORMAT (`d3dukmdt.h`) ────────────────────────────────────────────

/// `D3DDDIFMT_R8G8B8` — 24 bpp, no palette.
const D3DDDIFMT_R8G8B8: u32 = 0x14;
/// `D3DDDIFMT_A8R8G8B8` — 32 bpp, no palette.
const D3DDDIFMT_A8R8G8B8: u32 = 0x15;
/// `D3DDDIFMT_X8R8G8B8` — 32 bpp, no palette (the desktop format).
const D3DDDIFMT_X8R8G8B8: u32 = 0x16;
/// `D3DDDIFMT_R5G6B5` — 16 bpp, no palette.
const D3DDDIFMT_R5G6B5: u32 = 0x17;
/// `D3DDDIFMT_X1R5G5B5` — 16 bpp, no palette.
const D3DDDIFMT_X1R5G5B5: u32 = 0x18;
/// `D3DDDIFMT_A1R5G5B5` — 16 bpp, no palette.
const D3DDDIFMT_A1R5G5B5: u32 = 0x19;
/// `D3DDDIFMT_A4R4G4B4` — 16 bpp, no palette.
const D3DDDIFMT_A4R4G4B4: u32 = 0x1A;
/// `D3DDDIFMT_X4R4G4B4` — 16 bpp, no palette.
const D3DDDIFMT_X4R4G4B4: u32 = 0x1E;
/// `D3DDDIFMT_P8` — 8 bpp indexed, 256 palette entries.
const D3DDDIFMT_P8: u32 = 0x29;

/// `D3DKMT_OPENADAPTERFROMGDIDISPLAYNAME { WCHAR DeviceName[32];
/// D3DKMT_HANDLE hAdapter; LUID AdapterLuid;
/// D3DDDI_VIDEO_PRESENT_SOURCE_ID VidPnSourceId; }` — 32 UTF-16 units are 64
/// bytes, so the handle lands at 64.
const OPENADAPTERFROMGDIDISPLAYNAME_HADAPTER: u64 = 0x40;
/// `D3DKMT_OPENADAPTERFROMGDIDISPLAYNAME::AdapterLuid` (`LowPart`).
const OPENADAPTERFROMGDIDISPLAYNAME_LUID: u64 = 0x44;
/// `D3DKMT_OPENADAPTERFROMGDIDISPLAYNAME::VidPnSourceId`
const OPENADAPTERFROMGDIDISPLAYNAME_VIDPNSOURCE: u64 = 0x4C;
/// `D3DKMT_OPENADAPTERFROMGDIDISPLAYNAME::DeviceName` units.
const OPENADAPTERFROMGDIDISPLAYNAME_NAME_UNITS: usize = 32;

/// `D3DKMT_QUERYVIDEOMEMORYINFO { HANDLE hProcess; D3DKMT_HANDLE hAdapter;
/// D3DKMT_MEMORY_SEGMENT_GROUP MemorySegmentGroup; UINT64 Budget;
/// UINT64 CurrentUsage; UINT64 CurrentReservation;
/// UINT64 AvailableForReservation; UINT PhysicalAdapterIndex; }`
const QUERYVIDEOMEMORYINFO_HADAPTER: u64 = 8;
/// `D3DKMT_QUERYVIDEOMEMORYINFO::MemorySegmentGroup`
const QUERYVIDEOMEMORYINFO_SEGMENT_GROUP: u64 = 12;
/// `D3DKMT_QUERYVIDEOMEMORYINFO::Budget`
const QUERYVIDEOMEMORYINFO_BUDGET: u64 = 16;
/// `D3DKMT_QUERYVIDEOMEMORYINFO::CurrentUsage`
const QUERYVIDEOMEMORYINFO_CURRENT_USAGE: u64 = 24;
/// `D3DKMT_QUERYVIDEOMEMORYINFO::CurrentReservation`
const QUERYVIDEOMEMORYINFO_CURRENT_RESERVATION: u64 = 32;
/// `D3DKMT_QUERYVIDEOMEMORYINFO::AvailableForReservation`
const QUERYVIDEOMEMORYINFO_AVAILABLE_RESERVATION: u64 = 40;
/// `D3DKMT_QUERYVIDEOMEMORYINFO::PhysicalAdapterIndex`
const QUERYVIDEOMEMORYINFO_PHYSICAL_ADAPTER: u64 = 48;

/// `D3DKMT_SETVIDPNSOURCEOWNER { D3DKMT_HANDLE hDevice;
/// const D3DKMT_VIDPNSOURCEOWNER_TYPE *pType;
/// const D3DDDI_VIDEO_PRESENT_SOURCE_ID *pVidPnSourceId;
/// UINT VidPnSourceCount; }` — the `UINT` handle is followed by four bytes of
/// padding, so the first pointer lands at 8.
const SETVIDPNSOURCEOWNER_TYPES: u64 = 8;
/// `D3DKMT_SETVIDPNSOURCEOWNER::pVidPnSourceId`
const SETVIDPNSOURCEOWNER_SOURCES: u64 = 16;
/// `D3DKMT_SETVIDPNSOURCEOWNER::VidPnSourceCount`
const SETVIDPNSOURCEOWNER_COUNT: u64 = 24;

/// `D3DKMT_ESCAPE { D3DKMT_HANDLE hAdapter; D3DKMT_HANDLE hDevice;
/// D3DKMT_ESCAPETYPE Type; D3DDDI_ESCAPEFLAGS Flags; void *pPrivateDriverData;
/// UINT PrivateDriverDataSize; D3DKMT_HANDLE hContext; }`
const ESCAPE_TYPE: u64 = 8;
/// `D3DKMT_ESCAPE::pPrivateDriverData`
const ESCAPE_PRIVATE_DATA: u64 = 16;
/// `D3DKMT_ESCAPE::PrivateDriverDataSize`
const ESCAPE_PRIVATE_DATA_SIZE: u64 = 24;
/// `D3DKMT_ESCAPE::hContext` — `SET_PRESENT_RECT_WINE` carries the HWND here.
const ESCAPE_CONTEXT: u64 = 0x1C;

/// `D3DKMT_CREATEDCFROMMEMORY { void *pMemory; D3DDDIFORMAT Format; UINT Width;
/// UINT Height; UINT Pitch; HDC hDeviceDc; PALETTEENTRY *pColorTable; HDC hDc;
/// HANDLE hBitmap; }`
const CREATEDCFROMMEMORY_FORMAT: u64 = 8;
/// `D3DKMT_CREATEDCFROMMEMORY::Width`
const CREATEDCFROMMEMORY_WIDTH: u64 = 12;
/// `D3DKMT_CREATEDCFROMMEMORY::Height`
const CREATEDCFROMMEMORY_HEIGHT: u64 = 16;
/// `D3DKMT_CREATEDCFROMMEMORY::Pitch`
const CREATEDCFROMMEMORY_PITCH: u64 = 20;
/// `D3DKMT_CREATEDCFROMMEMORY::hDeviceDc`
const CREATEDCFROMMEMORY_DEVICE_DC: u64 = 24;
/// `D3DKMT_CREATEDCFROMMEMORY::pColorTable`
const CREATEDCFROMMEMORY_COLOR_TABLE: u64 = 32;
/// `D3DKMT_CREATEDCFROMMEMORY::hDc` — the out-DC.
const CREATEDCFROMMEMORY_HDC: u64 = 40;
/// `D3DKMT_CREATEDCFROMMEMORY::hBitmap` — the out-bitmap.
const CREATEDCFROMMEMORY_HBITMAP: u64 = 48;

/// `D3DKMT_DESTROYDCFROMMEMORY { HDC hDc; HANDLE hBitmap; }`
const DESTROYDCFROMMEMORY_HBITMAP: u64 = 8;

/// The one present source's current owner type, or `None` when nobody holds
/// it. One adapter and one device means one source and one owner: the
/// descriptor's `hDevice` is checked against [`DEVICE_HANDLE`], so there is no
/// per-device table to keep.
static VIDPN_SOURCE_OWNER: Mutex<Option<u32>> = Mutex::new(None);

/// Lock the present-source owner, surviving poisoning.
fn lock_vidpn_owner() -> std::sync::MutexGuard<'static, Option<u32>> {
    VIDPN_SOURCE_OWNER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The adapter's memory budget: the Metal device's largest buffer when the host
/// has one, 4 GiB otherwise.
///
/// Apple silicon has a single unified memory pool, so this one figure answers
/// both `D3DKMT_MEMORY_SEGMENT_GROUP` values — the same decision
/// `IDXGIAdapter::GetDesc` makes when it reports `maxBufferLength` as both
/// `DedicatedVideoMemory` and `SharedSystemMemory`.
fn adapter_memory_budget() -> u64 {
    #[cfg(target_os = "macos")]
    if let Some(gpu) = crate::gpu::shared_gpu() {
        return gpu.device().max_buffer_length();
    }
    FALLBACK_ADAPTER_MEMORY
}

/// The `(bit_count, palette_size)` a `D3DDDIFORMAT` describes, or `None` for a
/// format WIE does not wrap in a DC.
///
/// The table is Wine's `win32u/dib.c` one restricted to the formats that have a
/// plain `BI_RGB` DIB counterpart: `X1R5G5B5`/`R5G6B5`-style 16-bpp bitfields
/// are carried as their bit count only, because WIE's DIB record has no mask
/// fields (nothing rasterises a 16-bpp source yet).
fn dib_description(format: u32) -> Option<(u16, u32)> {
    match format {
        D3DDDIFMT_R8G8B8 => Some((24, 0)),
        D3DDDIFMT_A8R8G8B8 | D3DDDIFMT_X8R8G8B8 => Some((32, 0)),
        D3DDDIFMT_R5G6B5 | D3DDDIFMT_X1R5G5B5 | D3DDDIFMT_A1R5G5B5 | D3DDDIFMT_A4R4G4B4
        | D3DDDIFMT_X4R4G4B4 => Some((16, 0)),
        D3DDDIFMT_P8 => Some((8, 256)),
        _ => None,
    }
}

/// A DIB row stride: `width × bytes-per-pixel`, rounded up to a multiple of 4.
fn dib_stride(width: u32, bit_count: u16) -> Option<u32> {
    let bytes_per_pixel = u32::from(bit_count).div_ceil(8);
    width
        .checked_mul(bytes_per_pixel)?
        .checked_add(3)
        .map(|row| row & !3)
}

/// Handles `GDI32.dll!D3DKMTOpenAdapterFromGdiDisplayName` — the adapter behind
/// a GDI display device name.
///
/// `wined3d` reaches the adapter this way (`wined3d_get_primary_adapter_luid`,
/// and once per output in `wined3d_output_init`): it enumerates the displays,
/// takes the primary one's `DeviceName`, and asks for the adapter behind it.
/// WIE has one adapter behind one display, so the name must be that display's
/// name (`\\.\DISPLAY1`, what `EnumDisplayDevicesW` reports) — anything else is
/// the `STATUS_UNSUCCESSFUL` that makes `wined3d` fail the output.
pub fn handle_open_adapter_from_gdi_display_name(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let descriptor = ctx.engine.read_rcx()?;
    if descriptor == 0 {
        return ctx.finish(STATUS_UNSUCCESSFUL);
    }
    let device_name = read_utf16_lossy(
        &mut *ctx.engine,
        descriptor,
        OPENADAPTERFROMGDIDISPLAYNAME_NAME_UNITS,
    )
    .context("failed to read D3DKMT_OPENADAPTERFROMGDIDISPLAYNAME::DeviceName")?;
    if !device_name.eq_ignore_ascii_case(PRIMARY_DISPLAY_NAME) {
        tracing::debug!(
            target: "wie_gdi",
            device_name = %device_name,
            "D3DKMTOpenAdapterFromGdiDisplayName: unknown display name"
        );
        return ctx.finish(STATUS_UNSUCCESSFUL);
    }

    let engine = &mut *ctx.engine;
    write_u32(
        engine,
        checked_address(
            descriptor,
            OPENADAPTERFROMGDIDISPLAYNAME_HADAPTER,
            "OPENADAPTERFROMGDIDISPLAYNAME_HADAPTER",
        ),
        ADAPTER_HANDLE,
    )?;
    write_u32(
        engine,
        checked_address(
            descriptor,
            OPENADAPTERFROMGDIDISPLAYNAME_LUID,
            "OPENADAPTERFROMGDIDISPLAYNAME_LUID",
        ),
        ADAPTER_LUID_LOW,
    )?;
    write_u32(
        engine,
        checked_address(
            descriptor,
            OPENADAPTERFROMGDIDISPLAYNAME_LUID + 4,
            "OPENADAPTERFROMGDIDISPLAYNAME_LUID + 4",
        ),
        ADAPTER_LUID_HIGH,
    )?;
    write_u32(
        engine,
        checked_address(
            descriptor,
            OPENADAPTERFROMGDIDISPLAYNAME_VIDPNSOURCE,
            "OPENADAPTERFROMGDIDISPLAYNAME_VIDPNSOURCE",
        ),
        PRESENT_SOURCE_ID,
    )?;
    ctx.finish(STATUS_SUCCESS)
}

/// Handles `GDI32.dll!D3DKMTQueryVideoMemoryInfo` — the adapter's memory budget
/// for one segment group.
///
/// `wined3d_adapter_get_video_memory_info` reads all four figures to size its
/// resource budget; a failure there is survivable (it falls back to the
/// `IDXGIAdapter1::GetDesc` numbers) but reports nothing about the live device,
/// so WIE answers with the Metal device's own budget instead.
pub fn handle_query_video_memory_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let descriptor = ctx.engine.read_rcx()?;
    if descriptor == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let adapter = read_u32(
        &mut *ctx.engine,
        checked_address(
            descriptor,
            QUERYVIDEOMEMORYINFO_HADAPTER,
            "QUERYVIDEOMEMORYINFO_HADAPTER",
        ),
    )
    .context("failed to read D3DKMT_QUERYVIDEOMEMORYINFO::hAdapter")?;
    if adapter != ADAPTER_HANDLE {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let segment_group = read_u32(
        &mut *ctx.engine,
        checked_address(
            descriptor,
            QUERYVIDEOMEMORYINFO_SEGMENT_GROUP,
            "QUERYVIDEOMEMORYINFO_SEGMENT_GROUP",
        ),
    )
    .context("failed to read D3DKMT_QUERYVIDEOMEMORYINFO::MemorySegmentGroup")?;
    if segment_group != MEMORY_SEGMENT_GROUP_LOCAL
        && segment_group != MEMORY_SEGMENT_GROUP_NON_LOCAL
    {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    // Linked adapters do not exist here, so only physical adapter 0 is valid.
    let physical_adapter = read_u32(
        &mut *ctx.engine,
        checked_address(
            descriptor,
            QUERYVIDEOMEMORYINFO_PHYSICAL_ADAPTER,
            "QUERYVIDEOMEMORYINFO_PHYSICAL_ADAPTER",
        ),
    )
    .context("failed to read D3DKMT_QUERYVIDEOMEMORYINFO::PhysicalAdapterIndex")?;
    if physical_adapter != 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }

    let budget = adapter_memory_budget();
    let engine = &mut *ctx.engine;
    write_u64(
        engine,
        checked_address(descriptor, QUERYVIDEOMEMORYINFO_BUDGET, "Budget"),
        budget,
    )?;
    // Nothing is allocated through a WDDM allocator: resources live in guest
    // memory, so both the usage and the reservation are zero and the whole
    // budget is available for reservation (Wine answers `budget / 2`).
    write_u64(
        engine,
        checked_address(
            descriptor,
            QUERYVIDEOMEMORYINFO_CURRENT_USAGE,
            "CurrentUsage",
        ),
        0,
    )?;
    write_u64(
        engine,
        checked_address(
            descriptor,
            QUERYVIDEOMEMORYINFO_CURRENT_RESERVATION,
            "CurrentReservation",
        ),
        0,
    )?;
    write_u64(
        engine,
        checked_address(
            descriptor,
            QUERYVIDEOMEMORYINFO_AVAILABLE_RESERVATION,
            "AvailableForReservation",
        ),
        budget / 2,
    )?;
    tracing::debug!(
        target: "wie_gdi",
        segment_group,
        budget,
        "D3DKMTQueryVideoMemoryInfo"
    );
    ctx.finish(STATUS_SUCCESS)
}

/// Handles `GDI32.dll!D3DKMTSetVidPnSourceOwner` — take, change or release
/// ownership of the desktop's video-present source.
///
/// The rules are Wine's `NtGdiDdDDISetVidPnSourceOwner` ones, minus the
/// per-device table WIE has no use for (one device handle): `SHARED` is refused
/// with `STATUS_GRAPHICS_VIDPN_SOURCE_IN_USE` because Windows hands every source
/// to a DMM client, `EXCLUSIVEGDI` is unsupported, and `EXCLUSIVE` and
/// `EMULATED` cannot be swapped for one another without releasing first. A
/// count of zero releases the source, which is the form
/// `wined3d_output_release_ownership` sends.
pub fn handle_set_vidpn_source_owner(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let descriptor = ctx.engine.read_rcx()?;
    if descriptor == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let device = read_u32(&mut *ctx.engine, descriptor)
        .context("failed to read D3DKMT_SETVIDPNSOURCEOWNER::hDevice")?;
    if device != DEVICE_HANDLE {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let types = read_u64(
        &mut *ctx.engine,
        checked_address(
            descriptor,
            SETVIDPNSOURCEOWNER_TYPES,
            "SETVIDPNSOURCEOWNER_TYPES",
        ),
    )
    .context("failed to read D3DKMT_SETVIDPNSOURCEOWNER::pType")?;
    let sources = read_u64(
        &mut *ctx.engine,
        checked_address(
            descriptor,
            SETVIDPNSOURCEOWNER_SOURCES,
            "SETVIDPNSOURCEOWNER_SOURCES",
        ),
    )
    .context("failed to read D3DKMT_SETVIDPNSOURCEOWNER::pVidPnSourceId")?;
    let count = read_u32(
        &mut *ctx.engine,
        checked_address(
            descriptor,
            SETVIDPNSOURCEOWNER_COUNT,
            "SETVIDPNSOURCEOWNER_COUNT",
        ),
    )
    .context("failed to read D3DKMT_SETVIDPNSOURCEOWNER::VidPnSourceCount")?;

    if count == 0 {
        *lock_vidpn_owner() = None;
        return ctx.finish(STATUS_SUCCESS);
    }
    if count > PRESENT_SOURCE_COUNT || types == 0 || sources == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let owner_type = read_u32(&mut *ctx.engine, types)
        .context("failed to read D3DKMT_SETVIDPNSOURCEOWNER::pType[0]")?;
    let source = read_u32(&mut *ctx.engine, sources)
        .context("failed to read D3DKMT_SETVIDPNSOURCEOWNER::pVidPnSourceId[0]")?;
    if source != PRESENT_SOURCE_ID {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }

    let status = match owner_type {
        VIDPNSOURCEOWNER_UNOWNED => {
            *lock_vidpn_owner() = None;
            STATUS_SUCCESS
        }
        // Every source belongs to a DMM client on Windows, so a shared request
        // never succeeds there either.
        VIDPNSOURCEOWNER_SHARED => STATUS_GRAPHICS_VIDPN_SOURCE_IN_USE,
        // Exclusive *GDI* ownership is a mode no WDDM 1.2+ driver implements, and
        // Wine rejects it too rather than pretending it took.
        VIDPNSOURCEOWNER_EXCLUSIVEGDI => STATUS_INVALID_PARAMETER,
        VIDPNSOURCEOWNER_EXCLUSIVE | VIDPNSOURCEOWNER_EMULATED => {
            let mut owner = lock_vidpn_owner();
            let conflict = matches!(
                (*owner, owner_type),
                (Some(VIDPNSOURCEOWNER_EXCLUSIVE), VIDPNSOURCEOWNER_EMULATED)
                    | (Some(VIDPNSOURCEOWNER_EMULATED), VIDPNSOURCEOWNER_EXCLUSIVE)
            );
            if conflict {
                STATUS_INVALID_PARAMETER
            } else {
                *owner = Some(owner_type);
                STATUS_SUCCESS
            }
        }
        _ => STATUS_INVALID_PARAMETER,
    };
    tracing::debug!(
        target: "wie_gdi",
        owner_type,
        source,
        status = format_args!("0x{status:08X}"),
        "D3DKMTSetVidPnSourceOwner"
    );
    ctx.finish(status)
}

/// Handles `GDI32.dll!D3DKMTEscape` — the driver-private escape channel.
///
/// Exactly one escape type has a meaning here: `SET_PRESENT_RECT_WINE`, which
/// `wined3d` sends before a windowed present so the driver knows which
/// rectangle the swapchain owns. `wined3d` reads the status as a boolean
/// (`return !D3DKMTEscape(&escape)`), and a WIE window's present covers the
/// window's client area, so a known HWND and a well-formed `RECT` payload earn
/// `STATUS_SUCCESS`; anything else is `STATUS_INVALID_PARAMETER`, exactly as
/// Wine's own handler answers. Every other escape type belongs to a
/// kernel-mode driver WIE does not have and answers `STATUS_NOT_SUPPORTED`,
/// which is what a driver without that escape returns.
pub fn handle_escape(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let descriptor = ctx.engine.read_rcx()?;
    if descriptor == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let escape_type = read_u32(
        &mut *ctx.engine,
        checked_address(descriptor, ESCAPE_TYPE, "ESCAPE_TYPE"),
    )
    .context("failed to read D3DKMT_ESCAPE::Type")?;
    if escape_type != D3DKMT_ESCAPE_SET_PRESENT_RECT_WINE {
        tracing::debug!(
            target: "wie_gdi",
            escape_type = format_args!("0x{escape_type:08X}"),
            "D3DKMTEscape: no driver answers this escape type"
        );
        return ctx.finish(STATUS_NOT_SUPPORTED);
    }
    let data = read_u64(
        &mut *ctx.engine,
        checked_address(descriptor, ESCAPE_PRIVATE_DATA, "ESCAPE_PRIVATE_DATA"),
    )
    .context("failed to read D3DKMT_ESCAPE::pPrivateDriverData")?;
    let data_size = read_u32(
        &mut *ctx.engine,
        checked_address(
            descriptor,
            ESCAPE_PRIVATE_DATA_SIZE,
            "ESCAPE_PRIVATE_DATA_SIZE",
        ),
    )
    .context("failed to read D3DKMT_ESCAPE::PrivateDriverDataSize")?;
    let window = read_u32(
        &mut *ctx.engine,
        checked_address(descriptor, ESCAPE_CONTEXT, "ESCAPE_CONTEXT"),
    )
    .context("failed to read D3DKMT_ESCAPE::hContext")?;
    let window_handle = u64::from(window);
    let known = crate::user32::is_known_window(&mut *ctx.state, window_handle);
    if data == 0 || data_size != RECT_BYTE_LEN || !known {
        tracing::debug!(
            target: "wie_gdi",
            window_handle,
            data_size,
            "D3DKMTEscape(SET_PRESENT_RECT_WINE) rejected"
        );
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    ctx.finish(STATUS_SUCCESS)
}

/// Handles `GDI32.dll!D3DKMTCreateDCFromMemory` — wrap a block of guest memory
/// in a memory DC and an `HBITMAP` over it.
///
/// This is Wine's own extension, and `wined3d` uses it for both of its GDI
/// paths: the palette-less 32-bpp swapchain blit (`swapchain.c`) and the
/// ddraw-style texture upload (`texture.c`) hand it the resource's system
/// memory, then `StretchBlt` from the DC it returns. The record it creates is
/// an ordinary top-down `DibSection` — the same record `CreateDIBSection`
/// pushes, over the caller's pixels instead of a heap block — so the existing
/// blit lane reads those pixels with no new code path.
pub fn handle_create_dc_from_memory(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let descriptor = ctx.engine.read_rcx()?;
    if descriptor == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let memory = read_u64(&mut *ctx.engine, descriptor)
        .context("failed to read D3DKMT_CREATEDCFROMMEMORY::pMemory")?;
    if memory == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let format = read_u32(
        &mut *ctx.engine,
        checked_address(
            descriptor,
            CREATEDCFROMMEMORY_FORMAT,
            "CREATEDCFROMMEMORY_FORMAT",
        ),
    )
    .context("failed to read D3DKMT_CREATEDCFROMMEMORY::Format")?;
    let Some((bit_count, palette_size)) = dib_description(format) else {
        tracing::debug!(
            target: "wie_gdi",
            format = format_args!("0x{format:08X}"),
            "D3DKMTCreateDCFromMemory: unsupported D3DDDIFORMAT"
        );
        return ctx.finish(STATUS_INVALID_PARAMETER);
    };
    let width = read_u32(
        &mut *ctx.engine,
        checked_address(descriptor, CREATEDCFROMMEMORY_WIDTH, "WIDTH"),
    )
    .context("failed to read D3DKMT_CREATEDCFROMMEMORY::Width")?;
    let height = read_u32(
        &mut *ctx.engine,
        checked_address(descriptor, CREATEDCFROMMEMORY_HEIGHT, "HEIGHT"),
    )
    .context("failed to read D3DKMT_CREATEDCFROMMEMORY::Height")?;
    let pitch = read_u32(
        &mut *ctx.engine,
        checked_address(descriptor, CREATEDCFROMMEMORY_PITCH, "PITCH"),
    )
    .context("failed to read D3DKMT_CREATEDCFROMMEMORY::Pitch")?;
    let device_dc = read_u64(
        &mut *ctx.engine,
        checked_address(descriptor, CREATEDCFROMMEMORY_DEVICE_DC, "DEVICE_DC"),
    )
    .context("failed to read D3DKMT_CREATEDCFROMMEMORY::hDeviceDc")?;
    let color_table = read_u64(
        &mut *ctx.engine,
        checked_address(descriptor, CREATEDCFROMMEMORY_COLOR_TABLE, "COLOR_TABLE"),
    )
    .context("failed to read D3DKMT_CREATEDCFROMMEMORY::pColorTable")?;

    let Some(min_pitch) = dib_stride(width, bit_count) else {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    };
    let valid = width != 0 && height != 0 && device_dc != 0 && pitch >= min_pitch;
    if !valid {
        tracing::debug!(
            target: "wie_gdi",
            width,
            height,
            pitch,
            min_pitch,
            "D3DKMTCreateDCFromMemory: geometry rejected"
        );
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let Some(byte_len) = u64::from(pitch).checked_mul(u64::from(height)) else {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    };

    // `PALETTEENTRY` is `{ BYTE peRed; BYTE peGreen; BYTE peBlue; BYTE peFlags; }`,
    // and the DIB record stores the same bytes as a packed color.
    let mut entries = Vec::new();
    if palette_size > 0 {
        if color_table != 0 {
            entries.reserve(usize::try_from(palette_size).unwrap_or(0));
            // A `PALETTEENTRY` read as a `u32` is `peRed | peGreen << 8 |
            // peBlue << 16 | peFlags << 24`; the record keeps the color only.
            for index in 0..u64::from(palette_size) {
                let entry = checked_address(color_table, index.saturating_mul(4), "PALETTEENTRY");
                let packed = read_u32(&mut *ctx.engine, entry)
                    .context("failed to read D3DKMT_CREATEDCFROMMEMORY::pColorTable")?;
                entries.push(packed & 0x00FF_FFFF);
            }
        } else {
            entries = crate::gdi32::state::default_dib_color_table(bit_count);
        }
    }

    // Wine stores `biHeight = -Height` for these DIBs: the caller's memory is
    // top-down (row 0 is the top), which is the negative-height convention this
    // record already uses.
    let (Some(dib_width), Some(dib_height), Ok(dib_pitch)) = (
        i32::try_from(width).ok(),
        i32::try_from(height).ok().and_then(i32::checked_neg),
        i32::try_from(pitch),
    ) else {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    };

    let state = &mut *ctx.state;
    let bitmap = state.gdi_state().alloc_bitmap_handle();
    state.gdi_state().dibs.push(DibSection {
        handle: bitmap,
        width: dib_width,
        height: dib_height,
        bit_count,
        stride: dib_pitch,
        bits_va: memory,
        byte_len,
        color_table: entries,
        device: false,
        view: 0,
    });

    let dc = state.gdi_state().alloc_dc(DcKind::Memory);
    if let Some(record) = state.gdi_state().find_dc_mut(dc) {
        record.selected_bitmap = Some(bitmap);
    }

    let engine = &mut *ctx.engine;
    write_u64(
        engine,
        checked_address(descriptor, CREATEDCFROMMEMORY_HDC, "CREATEDCFROMMEMORY_HDC"),
        dc.as_u64(),
    )?;
    write_u64(
        engine,
        checked_address(
            descriptor,
            CREATEDCFROMMEMORY_HBITMAP,
            "CREATEDCFROMMEMORY_HBITMAP",
        ),
        bitmap.as_u64(),
    )?;
    tracing::debug!(
        target: "wie_gdi",
        memory,
        width,
        height,
        pitch,
        bit_count,
        dc = dc.as_u64(),
        bitmap = bitmap.as_u64(),
        "D3DKMTCreateDCFromMemory"
    );
    ctx.finish(STATUS_SUCCESS)
}

/// Handles `GDI32.dll!D3DKMTDestroyDCFromMemory` — drop a DC and bitmap a
/// `D3DKMTCreateDCFromMemory` call created.
///
/// The pixel memory is the caller's, so only the two records are dropped; the
/// handles must be a memory DC and a DIB this module (or `CreateDIBSection`)
/// knows, otherwise `STATUS_INVALID_PARAMETER` — Wine's handler checks the same
/// two object types and nothing else.
pub fn handle_destroy_dc_from_memory(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let descriptor = ctx.engine.read_rcx()?;
    if descriptor == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let dc_handle = read_u64(&mut *ctx.engine, descriptor)
        .context("failed to read D3DKMT_DESTROYDCFROMMEMORY::hDc")?;
    let bitmap_handle = read_u64(
        &mut *ctx.engine,
        checked_address(
            descriptor,
            DESTROYDCFROMMEMORY_HBITMAP,
            "DESTROYDCFROMMEMORY_HBITMAP",
        ),
    )
    .context("failed to read D3DKMT_DESTROYDCFROMMEMORY::hBitmap")?;

    let dc = Hdc::from(dc_handle);
    let bitmap = crate::handles::Hbitmap::from(bitmap_handle);
    let is_memory_dc = matches!(
        ctx.state.gdi_state().find_dc(dc).map(|record| record.kind),
        Some(DcKind::Memory)
    );
    let is_bitmap = ctx.state.gdi_state().find_dib(bitmap).is_some();
    if !is_memory_dc || !is_bitmap {
        tracing::debug!(
            target: "wie_gdi",
            dc_handle,
            bitmap_handle,
            is_memory_dc,
            is_bitmap,
            "D3DKMTDestroyDCFromMemory: handles are not a memory DC + bitmap pair"
        );
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let state = &mut *ctx.state;
    state.gdi_state().remove_dib(bitmap);
    state.gdi_state().remove_dc(dc);
    ctx.finish(STATUS_SUCCESS)
}

/// Handles `GDI32.dll!D3DKMTOpenAdapterFromLuid` — forwarded to
/// `NtGdiDdDDIOpenAdapterFromLuid` in [`crate::win32u`], which answers every
/// LUID with the one adapter's handle (no LUID check: there is one adapter, and
/// rejecting a LUID a guest read from `GetDesc` would only break it).
pub fn handle_open_adapter_from_luid(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    forward_to_win32u(
        ctx,
        "ntgdiddddiopenadapterfromluid",
        "D3DKMTOpenAdapterFromLuid",
    )
}

/// Handles `GDI32.dll!D3DKMTCloseAdapter` — forwarded to
/// `NtGdiDdDDICloseAdapter`, which validates the handle and frees nothing
/// (the adapter is the process-wide Metal device).
pub fn handle_close_adapter(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    forward_to_win32u(ctx, "ntgdiddddicloseadapter", "D3DKMTCloseAdapter")
}

/// Handles `GDI32.dll!D3DKMTCreateDevice` — forwarded to
/// `NtGdiDdDDICreateDevice`, which validates the adapter and hands out device
/// handle 2.
pub fn handle_create_device(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    forward_to_win32u(ctx, "ntgdiddddicreatedevice", "D3DKMTCreateDevice")
}

/// Handles `GDI32.dll!D3DKMTDestroyDevice` — releases the device's present
/// source, then forwards to `NtGdiDdDDIDestroyDevice`.
///
/// The release happens here because it is the only state a device owns, and
/// `wined3d` destroys a device without releasing its output first
/// (`wined3d_output_cleanup` destroys, `wined3d_adapter_cleanup` closes).
pub fn handle_destroy_device(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    *lock_vidpn_owner() = None;
    forward_to_win32u(ctx, "ntgdiddddidestroydevice", "D3DKMTDestroyDevice")
}

/// Run the `win32u` implementation of `name`, failing loudly if the bridge has
/// no row for it.
///
/// The gdi32 thunks and the `NtGdiDdDDI*` entry points share one argument and
/// one descriptor layout, so the forward passes the call through untouched —
/// the same reason [`crate::win32u`]'s `Route::Gdi32` rows are re-packed in
/// neither direction.
fn forward_to_win32u(
    ctx: &mut HandlerContext<'_>,
    name: &str,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    match crate::win32u::dispatch(ctx, name)? {
        Some(result) => Ok(result),
        None => anyhow::bail!("{api_name} has no win32u bridge target ({name})"),
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use crate::test_support::{test_engine, test_environment, test_state_with_bump_heap};
    use crate::{WinApiHandlerResult, WinApiState, WindowRecord};
    use wie_cpu::{CpuEngine, IcedCpu};

    /// A guest scratch page well inside the mapped test pages.
    const SCRATCH: u64 = 0x8000;
    const HWND: u64 = 0x6610_0001;

    /// Dispatch `handler` with `argument` in RCX and return its RAX.
    fn call(
        engine: &mut IcedCpu,
        state: &mut WinApiState,
        handler: fn(&mut HandlerContext<'_>) -> Result<WinApiHandlerResult>,
        argument: u64,
    ) -> u64 {
        engine.write_rcx(argument).expect("rcx");
        engine.write_rsp(0x100_FF00).expect("rsp");
        let result = handler(&mut HandlerContext::new(engine, test_environment(), state))
            .expect("handler should not fail");
        result.return_value
    }

    fn write_u32_at(engine: &mut IcedCpu, address: u64, value: u32) {
        write_u32(engine, address, value).expect("write guest u32");
    }

    fn write_u64_at(engine: &mut IcedCpu, address: u64, value: u64) {
        write_u64(engine, address, value).expect("write guest u64");
    }

    fn read_u32_at(engine: &mut IcedCpu, address: u64) -> u32 {
        read_u32(engine, address).expect("read guest u32")
    }

    fn read_u64_at(engine: &mut IcedCpu, address: u64) -> u64 {
        read_u64(engine, address).expect("read guest u64")
    }

    /// The window handle in the `D3DKMT_HANDLE`-sized slot `hContext` is.
    fn hwnd32() -> u32 {
        u32::try_from(HWND).expect("test HWND fits a D3DKMT_HANDLE slot")
    }

    fn state_with_window() -> WinApiState {
        let mut state = test_state_with_bump_heap();
        state.window_state().windows.push(WindowRecord {
            handle: crate::handles::Hwnd::from(HWND),
            title: "Adapter".to_owned(),
            visible: true,
            ..Default::default()
        });
        state
    }

    fn write_display_name(engine: &mut IcedCpu, name: &str) {
        let units: Vec<u16> = name.encode_utf16().collect();
        engine
            .mem_write(SCRATCH, &crate::guest_string::utf16_units_to_le(&units))
            .expect("write device name");
    }

    #[test]
    fn open_adapter_from_gdi_display_name_reports_the_one_adapter() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        write_display_name(&mut engine, "\\\\.\\DISPLAY1");

        let status = call(
            &mut engine,
            &mut state,
            handle_open_adapter_from_gdi_display_name,
            SCRATCH,
        );

        assert_eq!(status, STATUS_SUCCESS);
        assert_eq!(
            read_u32_at(
                &mut engine,
                SCRATCH + OPENADAPTERFROMGDIDISPLAYNAME_HADAPTER
            ),
            ADAPTER_HANDLE
        );
        assert_eq!(
            read_u32_at(&mut engine, SCRATCH + OPENADAPTERFROMGDIDISPLAYNAME_LUID),
            ADAPTER_LUID_LOW
        );
        assert_eq!(
            read_u32_at(
                &mut engine,
                SCRATCH + OPENADAPTERFROMGDIDISPLAYNAME_LUID + 4
            ),
            ADAPTER_LUID_HIGH
        );
        assert_eq!(
            read_u32_at(
                &mut engine,
                SCRATCH + OPENADAPTERFROMGDIDISPLAYNAME_VIDPNSOURCE
            ),
            PRESENT_SOURCE_ID
        );
    }

    #[test]
    fn open_adapter_from_gdi_display_name_rejects_a_second_display() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        write_display_name(&mut engine, "\\\\.\\DISPLAY2");
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_open_adapter_from_gdi_display_name,
                SCRATCH
            ),
            STATUS_UNSUCCESSFUL,
            "there is one display, so DISPLAY2 has no adapter behind it"
        );
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_open_adapter_from_gdi_display_name,
                0
            ),
            STATUS_UNSUCCESSFUL,
            "a NULL descriptor is the gdi32 wrapper's own failure"
        );
    }

    #[test]
    fn query_video_memory_info_reports_the_device_budget() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        write_u32_at(
            &mut engine,
            SCRATCH + QUERYVIDEOMEMORYINFO_HADAPTER,
            ADAPTER_HANDLE,
        );
        write_u32_at(
            &mut engine,
            SCRATCH + QUERYVIDEOMEMORYINFO_SEGMENT_GROUP,
            MEMORY_SEGMENT_GROUP_LOCAL,
        );

        let status = call(
            &mut engine,
            &mut state,
            handle_query_video_memory_info,
            SCRATCH,
        );

        assert_eq!(status, STATUS_SUCCESS);
        let budget = read_u64_at(&mut engine, SCRATCH + QUERYVIDEOMEMORYINFO_BUDGET);
        assert!(budget > 0, "the adapter reports a non-zero budget");
        assert_eq!(
            read_u64_at(
                &mut engine,
                SCRATCH + QUERYVIDEOMEMORYINFO_AVAILABLE_RESERVATION
            ),
            budget / 2
        );
        assert_eq!(
            read_u64_at(&mut engine, SCRATCH + QUERYVIDEOMEMORYINFO_CURRENT_USAGE),
            0
        );
        assert_eq!(
            read_u64_at(
                &mut engine,
                SCRATCH + QUERYVIDEOMEMORYINFO_CURRENT_RESERVATION
            ),
            0
        );
    }

    #[test]
    fn query_video_memory_info_rejects_an_unknown_segment_group() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        write_u32_at(
            &mut engine,
            SCRATCH + QUERYVIDEOMEMORYINFO_HADAPTER,
            ADAPTER_HANDLE,
        );
        write_u32_at(&mut engine, SCRATCH + QUERYVIDEOMEMORYINFO_SEGMENT_GROUP, 7);
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_query_video_memory_info,
                SCRATCH
            ),
            STATUS_INVALID_PARAMETER
        );

        write_u32_at(
            &mut engine,
            SCRATCH + QUERYVIDEOMEMORYINFO_SEGMENT_GROUP,
            MEMORY_SEGMENT_GROUP_NON_LOCAL,
        );
        write_u32_at(&mut engine, SCRATCH + QUERYVIDEOMEMORYINFO_HADAPTER, 9);
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_query_video_memory_info,
                SCRATCH
            ),
            STATUS_INVALID_PARAMETER,
            "only the one adapter handle is valid"
        );
    }

    /// Build a `D3DKMT_SETVIDPNSOURCEOWNER` at `SCRATCH` for `owner_type`, with
    /// `types`/`sources` arrays at `SCRATCH + 0x40`/`SCRATCH + 0x44`.
    fn write_owner_descriptor(engine: &mut IcedCpu, owner_type: u32, source: u32, count: u32) {
        write_u32_at(engine, SCRATCH, DEVICE_HANDLE);
        write_u32_at(engine, SCRATCH + 0x40, owner_type);
        write_u32_at(engine, SCRATCH + 0x44, source);
        let (types, sources) = if count == 0 {
            (0, 0)
        } else {
            (SCRATCH + 0x40, SCRATCH + 0x44)
        };
        write_u64_at(engine, SCRATCH + SETVIDPNSOURCEOWNER_TYPES, types);
        write_u64_at(engine, SCRATCH + SETVIDPNSOURCEOWNER_SOURCES, sources);
        write_u32_at(engine, SCRATCH + SETVIDPNSOURCEOWNER_COUNT, count);
    }

    #[test]
    fn set_vidpn_source_owner_takes_and_releases_exclusive_ownership() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        *lock_vidpn_owner() = None;

        write_owner_descriptor(&mut engine, VIDPNSOURCEOWNER_EXCLUSIVE, 0, 1);
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_set_vidpn_source_owner,
                SCRATCH
            ),
            STATUS_SUCCESS,
            "exclusive ownership of the only source succeeds"
        );
        assert_eq!(*lock_vidpn_owner(), Some(VIDPNSOURCEOWNER_EXCLUSIVE));

        // Repeating the same request is idempotent.
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_set_vidpn_source_owner,
                SCRATCH
            ),
            STATUS_SUCCESS
        );

        write_owner_descriptor(&mut engine, VIDPNSOURCEOWNER_UNOWNED, 0, 0);
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_set_vidpn_source_owner,
                SCRATCH
            ),
            STATUS_SUCCESS
        );
        assert_eq!(*lock_vidpn_owner(), None, "a count of zero releases it");
    }

    #[test]
    fn set_vidpn_source_owner_refuses_shared_and_mixed_ownership() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        *lock_vidpn_owner() = None;

        write_owner_descriptor(&mut engine, VIDPNSOURCEOWNER_SHARED, 0, 1);
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_set_vidpn_source_owner,
                SCRATCH
            ),
            STATUS_GRAPHICS_VIDPN_SOURCE_IN_USE,
            "Windows hands every source to a DMM client"
        );

        write_owner_descriptor(&mut engine, VIDPNSOURCEOWNER_EXCLUSIVE, 0, 1);
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_set_vidpn_source_owner,
                SCRATCH
            ),
            STATUS_SUCCESS
        );

        // EXCLUSIVE cannot turn into EMULATED without a release first.
        write_owner_descriptor(&mut engine, VIDPNSOURCEOWNER_EMULATED, 0, 1);
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_set_vidpn_source_owner,
                SCRATCH
            ),
            STATUS_INVALID_PARAMETER
        );

        write_owner_descriptor(&mut engine, VIDPNSOURCEOWNER_EXCLUSIVEGDI, 0, 1);
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_set_vidpn_source_owner,
                SCRATCH
            ),
            STATUS_INVALID_PARAMETER,
            "EXCLUSIVEGDI is unsupported, exactly as in Wine"
        );

        // A source id the adapter does not drive.
        write_owner_descriptor(&mut engine, VIDPNSOURCEOWNER_EXCLUSIVE, 1, 1);
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_set_vidpn_source_owner,
                SCRATCH
            ),
            STATUS_INVALID_PARAMETER
        );
        *lock_vidpn_owner() = None;
    }

    #[test]
    fn escape_accepts_the_present_rect_for_a_known_window() {
        let mut engine = test_engine();
        let mut state = state_with_window();
        write_u32_at(
            &mut engine,
            SCRATCH + ESCAPE_TYPE,
            D3DKMT_ESCAPE_SET_PRESENT_RECT_WINE,
        );
        write_u64_at(&mut engine, SCRATCH + ESCAPE_PRIVATE_DATA, SCRATCH + 0x80);
        write_u32_at(
            &mut engine,
            SCRATCH + ESCAPE_PRIVATE_DATA_SIZE,
            RECT_BYTE_LEN,
        );
        write_u32_at(&mut engine, SCRATCH + ESCAPE_CONTEXT, hwnd32());
        assert_eq!(
            call(&mut engine, &mut state, handle_escape, SCRATCH),
            STATUS_SUCCESS
        );

        // A window WIE does not know, then a payload of the wrong size.
        write_u32_at(&mut engine, SCRATCH + ESCAPE_CONTEXT, 0x1234);
        assert_eq!(
            call(&mut engine, &mut state, handle_escape, SCRATCH),
            STATUS_INVALID_PARAMETER
        );
        write_u32_at(&mut engine, SCRATCH + ESCAPE_CONTEXT, hwnd32());
        write_u32_at(&mut engine, SCRATCH + ESCAPE_PRIVATE_DATA_SIZE, 8);
        assert_eq!(
            call(&mut engine, &mut state, handle_escape, SCRATCH),
            STATUS_INVALID_PARAMETER
        );
    }

    #[test]
    fn escape_reports_an_unsupported_type_as_not_supported() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        write_u32_at(&mut engine, SCRATCH + ESCAPE_TYPE, 1);
        assert_eq!(
            call(&mut engine, &mut state, handle_escape, SCRATCH),
            STATUS_NOT_SUPPORTED,
            "no kernel-mode driver answers a driver-private escape"
        );
    }

    /// Build a `D3DKMT_CREATEDCFROMMEMORY` at `SCRATCH` describing a 4×3
    /// `X8R8G8B8` surface at `SCRATCH + 0x200`.
    fn write_create_dc_descriptor(engine: &mut IcedCpu, format: u32, width: u32, pitch: u32) {
        write_u64_at(engine, SCRATCH, SCRATCH + 0x200);
        write_u32_at(engine, SCRATCH + CREATEDCFROMMEMORY_FORMAT, format);
        write_u32_at(engine, SCRATCH + CREATEDCFROMMEMORY_WIDTH, width);
        write_u32_at(engine, SCRATCH + CREATEDCFROMMEMORY_HEIGHT, 3);
        write_u32_at(engine, SCRATCH + CREATEDCFROMMEMORY_PITCH, pitch);
        write_u64_at(engine, SCRATCH + CREATEDCFROMMEMORY_DEVICE_DC, 0x6810_0000);
        write_u64_at(engine, SCRATCH + CREATEDCFROMMEMORY_COLOR_TABLE, 0);
    }

    #[test]
    fn create_dc_from_memory_wraps_the_guest_pixels_in_a_top_down_dib() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        write_create_dc_descriptor(&mut engine, D3DDDIFMT_X8R8G8B8, 4, 16);

        let status = call(
            &mut engine,
            &mut state,
            handle_create_dc_from_memory,
            SCRATCH,
        );

        assert_eq!(status, STATUS_SUCCESS);
        let dc = read_u64_at(&mut engine, SCRATCH + CREATEDCFROMMEMORY_HDC);
        let bitmap = read_u64_at(&mut engine, SCRATCH + CREATEDCFROMMEMORY_HBITMAP);
        assert!(dc != 0 && bitmap != 0, "both out-handles are written");

        let dib = state
            .gdi_state()
            .find_dib(crate::handles::Hbitmap::from(bitmap))
            .expect("the bitmap is a DIB section record");
        assert_eq!(dib.bits_va, SCRATCH + 0x200, "the caller's own pixels");
        assert_eq!((dib.width, dib.height), (4, -3), "top-down like Wine's");
        assert_eq!(dib.bit_count, 32);
        assert_eq!(dib.stride, 16);
        assert_eq!(dib.byte_len, 48);

        let record = state
            .gdi_state()
            .find_dc(Hdc::from(dc))
            .expect("the DC exists");
        assert_eq!(record.kind, DcKind::Memory);
        assert_eq!(
            record.selected_bitmap.map(crate::handles::Hbitmap::as_u64),
            Some(bitmap),
            "the bitmap is selected into the returned DC"
        );
    }

    #[test]
    fn create_dc_from_memory_rejects_bad_geometry_and_formats() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();

        // A 4-pixel-wide 32-bpp row needs 16 bytes; 8 is too short.
        write_create_dc_descriptor(&mut engine, D3DDDIFMT_X8R8G8B8, 4, 8);
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_create_dc_from_memory,
                SCRATCH
            ),
            STATUS_INVALID_PARAMETER
        );

        // A format with no DIB counterpart (D3DDDIFMT_UNKNOWN).
        write_create_dc_descriptor(&mut engine, 0, 4, 16);
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_create_dc_from_memory,
                SCRATCH
            ),
            STATUS_INVALID_PARAMETER
        );

        // A null pixel pointer.
        write_u64_at(&mut engine, SCRATCH, 0);
        write_u32_at(
            &mut engine,
            SCRATCH + CREATEDCFROMMEMORY_FORMAT,
            D3DDDIFMT_X8R8G8B8,
        );
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_create_dc_from_memory,
                SCRATCH
            ),
            STATUS_INVALID_PARAMETER
        );
    }

    #[test]
    fn create_dc_from_memory_seeds_a_palette_for_p8() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        write_create_dc_descriptor(&mut engine, D3DDDIFMT_P8, 8, 8);
        // A P8 surface has no DIB record the blit lane reads, but the palette
        // the caller sent must land on the record.
        for index in 0..4_u32 {
            let entry = SCRATCH + 0x300 + u64::from(index) * 4;
            engine
                .mem_write(entry, &[index as u8, 0x20, 0x40, 0])
                .expect("write palette entry");
        }
        write_u64_at(
            &mut engine,
            SCRATCH + CREATEDCFROMMEMORY_COLOR_TABLE,
            SCRATCH + 0x300,
        );

        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_create_dc_from_memory,
                SCRATCH
            ),
            STATUS_SUCCESS
        );
        let bitmap = read_u64_at(&mut engine, SCRATCH + CREATEDCFROMMEMORY_HBITMAP);
        let dib = state
            .gdi_state()
            .find_dib(crate::handles::Hbitmap::from(bitmap))
            .expect("the bitmap is a DIB section record");
        assert_eq!(dib.bit_count, 8);
        assert_eq!(dib.color_table.len(), 256, "P8 carries the full ramp");
        // { peRed 0x01, peGreen 0x20, peBlue 0x40, peFlags 0 } packs as
        // 0x00BBGGRR: 0x40 << 16 | 0x20 << 8 | 0x01.
        assert_eq!(dib.color_table[1], 0x0040_2001);
    }

    #[test]
    fn destroy_dc_from_memory_drops_both_records() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        write_create_dc_descriptor(&mut engine, D3DDDIFMT_X8R8G8B8, 4, 16);
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_create_dc_from_memory,
                SCRATCH
            ),
            STATUS_SUCCESS
        );
        let dc = read_u64_at(&mut engine, SCRATCH + CREATEDCFROMMEMORY_HDC);
        let bitmap = read_u64_at(&mut engine, SCRATCH + CREATEDCFROMMEMORY_HBITMAP);

        // The destroy descriptor reuses the scratch page.
        write_u64_at(&mut engine, SCRATCH, dc);
        write_u64_at(&mut engine, SCRATCH + DESTROYDCFROMMEMORY_HBITMAP, bitmap);
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_destroy_dc_from_memory,
                SCRATCH
            ),
            STATUS_SUCCESS
        );
        assert!(
            state.gdi_state().find_dc(Hdc::from(dc)).is_none(),
            "the DC record is gone"
        );
        assert!(
            state
                .gdi_state()
                .find_dib(crate::handles::Hbitmap::from(bitmap))
                .is_none(),
            "the bitmap record is gone"
        );

        // A second destroy finds neither handle.
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_destroy_dc_from_memory,
                SCRATCH
            ),
            STATUS_INVALID_PARAMETER
        );
    }

    #[test]
    fn device_thunks_forward_to_win32u() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();

        // OpenAdapterFromLuid writes the adapter handle at +8.
        write_u32_at(
            &mut engine,
            SCRATCH + OPENADAPTERFROMLUID_HADAPTER_OFFSET,
            0,
        );
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_open_adapter_from_luid,
                SCRATCH
            ),
            STATUS_SUCCESS
        );
        assert_eq!(
            read_u32_at(&mut engine, SCRATCH + OPENADAPTERFROMLUID_HADAPTER_OFFSET),
            ADAPTER_HANDLE
        );

        // CreateDevice: hAdapter at +0, hDevice written at +12.
        write_u32_at(&mut engine, SCRATCH, ADAPTER_HANDLE);
        assert_eq!(
            call(&mut engine, &mut state, handle_create_device, SCRATCH),
            STATUS_SUCCESS
        );
        assert_eq!(read_u32_at(&mut engine, SCRATCH + 12), DEVICE_HANDLE);

        // Take ownership, then prove destroying the device releases it.
        write_owner_descriptor(&mut engine, VIDPNSOURCEOWNER_EXCLUSIVE, 0, 1);
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_set_vidpn_source_owner,
                SCRATCH
            ),
            STATUS_SUCCESS
        );
        assert_eq!(*lock_vidpn_owner(), Some(VIDPNSOURCEOWNER_EXCLUSIVE));
        write_u32_at(&mut engine, SCRATCH, DEVICE_HANDLE);
        assert_eq!(
            call(&mut engine, &mut state, handle_destroy_device, SCRATCH),
            STATUS_SUCCESS
        );
        assert_eq!(*lock_vidpn_owner(), None, "destroying releases the source");

        // CloseAdapter validates the handle.
        write_u32_at(&mut engine, SCRATCH, ADAPTER_HANDLE);
        assert_eq!(
            call(&mut engine, &mut state, handle_close_adapter, SCRATCH),
            STATUS_SUCCESS
        );
        write_u32_at(&mut engine, SCRATCH, 7);
        assert_eq!(
            call(&mut engine, &mut state, handle_close_adapter, SCRATCH),
            STATUS_INVALID_PARAMETER
        );
    }

    /// `D3DKMT_OPENADAPTERFROMLUID { LUID AdapterLuid; D3DKMT_HANDLE hAdapter; }`
    /// — the handle follows the eight-byte LUID.
    const OPENADAPTERFROMLUID_HADAPTER_OFFSET: u64 = 8;
}
