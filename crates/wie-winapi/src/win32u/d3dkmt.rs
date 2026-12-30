//! `NtGdiDdDDI*` — the D3DKMT entry points behind the DirectX kernel thunks.
//!
//! A D3D/DXGI guest opens an *adapter* (the GPU), creates a *device* on it, and
//! queries display modes and memory: that is the whole of what a userspace
//! driver needs from the kernel thunk layer before it starts submitting
//! command buffers. WIE has a real GPU behind them ([`crate::gpu::shared_gpu`]),
//! so these answer with the Metal device's own identity and budget instead of
//! failing a probe and pushing the guest onto a fallback path.
//!
//! # Handle space
//!
//! Adapter and device handles are DWORDs in a namespace of their own — they
//! never alias an `HDC` or a kernel `HANDLE` — so they are plain constants.
//! Nothing in this module tracks lifetime: the adapter is the process-wide Metal
//! device, and a "device" is a name the guest may create and destroy as often as
//! it likes.
//!
//! # Struct layouts
//!
//! Every offset below is from the WDK's `d3dkmthk.h` as Wine 11 publishes it
//! (`include/ddk/d3dkmthk.h`). They are x64 offsets on the guest side, and each
//! constant names the field it addresses so a layout question is answerable
//! without re-deriving the struct.
//!
//! # What is deliberately not answered
//!
//! `NtGdiDdDDIQueryStatistics` returns success and writes nothing, exactly as
//! Wine's own implementation does: the statistics union is large, versioned, and
//! read only by profilers. `NtGdiDdDDIQueryAdapterInfo` answers the three query
//! types a driver probes for memory and version, and reports
//! `STATUS_NOT_IMPLEMENTED` for the rest rather than zero-filling a struct whose
//! meaning depends on the type.

use anyhow::{Context, Result};

use super::Route;
use crate::guest_memory::{checked_address, read_u32, read_u64, write_u32, write_u64};
use crate::{HandlerContext, WinApiHandlerResult};

const STATUS_SUCCESS: u64 = 0;
const STATUS_INVALID_PARAMETER: u64 = 0xC000_000D;
const STATUS_NOT_IMPLEMENTED: u64 = 0xC000_0002;

/// `KMTQAITYPE_GETSEGMENTSIZE` — the memory budget of the queried segment.
const KMTQAITYPE_GETSEGMENTSIZE: u32 = 3;
/// `KMTQAITYPE_CHECKDRIVERUPDATESTATUS` — `BOOL`: is a driver update pending.
const KMTQAITYPE_CHECKDRIVERUPDATESTATUS: u32 = 11;
/// `KMTQAITYPE_DRIVERVERSION` — a [`D3DKMT_DRIVERVERSION`] value.
const KMTQAITYPE_DRIVERVERSION: u32 = 13;
/// `KMT_DRIVERVERSION_WDDM_3_1`, the WDDM level WIE presents as.
const KMT_DRIVERVERSION_WDDM_3_1: u32 = 3100;

/// The adapter handle every enumeration reports.
const ADAPTER_HANDLE: u32 = 1;
/// The device handle a successful `CreateDevice` reports.
const DEVICE_HANDLE: u32 = 2;

/// `LUID::LowPart` of the reported adapter — a stable, non-zero identifier.
const ADAPTER_LUID_LOW: u32 = 0x0001_0001;
/// `LUID::HighPart` of the reported adapter.
const ADAPTER_LUID_HIGH: u32 = 0;

/// How many video-present sources the adapter drives: the desktop.
const PRESENT_SOURCE_COUNT: u32 = 1;

/// `D3DDDIFMT_X8R8G8B8` — the desktop display-mode format (WDK `d3dukmdt.h`).
const D3DDDIFMT_X8R8G8B8: u32 = 22;
/// `D3DDDI_SCANLINEORDERING_PROGRESSIVE` — the only ordering a flat panel has.
const D3DDDI_SCANLINEORDERING_PROGRESSIVE: u32 = 0;
/// Vertical refresh reported for the current desktop mode, in Hz.
const MODE_REFRESH_HZ: u32 = 60;

/// `D3DKMT_OPENADAPTERFROMLUID { LUID AdapterLuid; D3DKMT_HANDLE hAdapter; }`
/// — the handle is written back at offset 8.
const OPENADAPTERFROMLUID_HADAPTER: u64 = 8;

/// `D3DKMT_OPENADAPTERFROMHDC { HDC hDc; D3DKMT_HANDLE hAdapter;
/// LUID AdapterLuid; D3DDDI_VIDEO_PRESENT_SOURCE_ID VidPnSourceId; }`
const OPENADAPTERFROMHDC_HADAPTER: u64 = 8;
/// `D3DKMT_OPENADAPTERFROMHDC::AdapterLuid`
const OPENADAPTERFROMHDC_LUID: u64 = 12;
/// `D3DKMT_OPENADAPTERFROMHDC::VidPnSourceId`
const OPENADAPTERFROMHDC_VIDPNSOURCE: u64 = 20;

/// `D3DKMT_ENUMADAPTERS { ULONG NumAdapters; D3DKMT_ADAPTERINFO Adapters[16]; }`
const ENUMADAPTERS_ADAPTERS: u64 = 4;

/// `D3DKMT_ADAPTERINFO { D3DKMT_HANDLE hAdapter; LUID AdapterLuid;
/// ULONG NumOfSources; BOOL bPrecisePresentRegionsPreferred; }` — 20 bytes,
/// so successive entries are 20 apart.
const ADAPTERINFO_SIZE: u64 = 20;
/// `D3DKMT_ADAPTERINFO::AdapterLuid`
const ADAPTERINFO_LUID: u64 = 4;
/// `D3DKMT_ADAPTERINFO::NumOfSources`
const ADAPTERINFO_SOURCES: u64 = 12;
/// `D3DKMT_ADAPTERINFO::bPrecisePresentRegionsPreferred`
const ADAPTERINFO_PRECISE_PRESENT: u64 = 16;

/// `D3DKMT_ENUMADAPTERS2 { ULONG NumAdapters; D3DKMT_ADAPTERINFO *pAdapters; }`
const ENUMADAPTERS2_PADAPTERS: u64 = 8;

/// `D3DKMT_CLOSEADAPTER { D3DKMT_HANDLE hAdapter; }`
const CLOSEADAPTER_HADAPTER: u64 = 0;

/// `D3DKMT_QUERYADAPTERINFO { D3DKMT_HANDLE hAdapter; KMTQUERYADAPTERINFOTYPE
/// Type; VOID *pPrivateDriverData; UINT PrivateDriverDataSize; }`
const QUERYADAPTERINFO_TYPE: u64 = 8;
/// `D3DKMT_QUERYADAPTERINFO::pPrivateDriverData`
const QUERYADAPTERINFO_DATA: u64 = 16;
/// `D3DKMT_QUERYADAPTERINFO::PrivateDriverDataSize`
const QUERYADAPTERINFO_DATA_SIZE: u64 = 24;

/// `D3DKMT_CREATEDEVICE { union { D3DKMT_HANDLE hAdapter; VOID *pAdapter; };
/// D3DKMT_CREATEDEVICEFLAGS Flags; D3DKMT_HANDLE hDevice; … }` — the flags word
/// is 32 bits after the pointer-sized union, so the out-handle lands at 12.
const CREATEDEVICE_HDEVICE: u64 = 12;

/// `D3DKMT_DESTROYDEVICE { D3DKMT_HANDLE hDevice; }`
const DESTROYDEVICE_HDEVICE: u64 = 0;

/// `D3DKMT_GETDISPLAYMODELIST { D3DKMT_HANDLE hAdapter;
/// D3DDDI_VIDEO_PRESENT_SOURCE_ID VidPnSourceId; UINT ModeCount;
/// D3DKMT_DISPLAYMODE *pModeList; }`
const GETDISPLAYMODELIST_MODE_COUNT: u64 = 8;
/// `D3DKMT_GETDISPLAYMODELIST::pModeList`
const GETDISPLAYMODELIST_MODES: u64 = 16;

/// `D3DKMT_DISPLAYMODE { UINT Width; UINT Height; D3DDDIFORMAT Format;
/// UINT IntegerRefreshRate; UINT RefreshRateDenominator;
/// UINT RefreshRateNumerator; D3DDDI_SCANLINEORDERING ScanLineOrdering; }`
const DISPLAYMODE_WIDTH: u64 = 0;
/// `D3DKMT_DISPLAYMODE::Height`
const DISPLAYMODE_HEIGHT: u64 = 4;
/// `D3DKMT_DISPLAYMODE::Format`
const DISPLAYMODE_FORMAT: u64 = 8;
/// `D3DKMT_DISPLAYMODE::IntegerRefreshRate`
const DISPLAYMODE_REFRESH: u64 = 12;
/// `D3DKMT_DISPLAYMODE::RefreshRateDenominator` — 1 for an integer rate.
const DISPLAYMODE_REFRESH_DENOMINATOR: u64 = 16;
/// `D3DKMT_DISPLAYMODE::RefreshRateNumerator`
const DISPLAYMODE_REFRESH_NUMERATOR: u64 = 20;
/// `D3DKMT_DISPLAYMODE::ScanLineOrdering`
const DISPLAYMODE_SCANLINE_ORDER: u64 = 24;

/// The adapter name when no Metal device is available.
const FALLBACK_ADAPTER_NAME: &str = "WIE Software Adapter";
/// The memory budget reported when no Metal device is available: 4 GiB.
const FALLBACK_ADAPTER_MEMORY: u64 = 4 * 1024 * 1024 * 1024;

/// The implemented `NtGdiDdDDI*` surface, and what answers each name.
pub(crate) const DISPATCH: &[(&str, Route)] = &[
    (
        "ntgdiddddiopenadapterfromluid",
        Route::Adapter(handle_open_adapter_from_luid),
    ),
    (
        "ntgdiddddiopenadapterfromhdc",
        Route::Adapter(handle_open_adapter_from_hdc),
    ),
    (
        "ntgdiddddienumadapters",
        Route::Adapter(handle_enum_adapters),
    ),
    (
        "ntgdiddddienumadapters2",
        Route::Adapter(handle_enum_adapters2),
    ),
    (
        "ntgdiddddicloseadapter",
        Route::Adapter(handle_close_adapter),
    ),
    (
        "ntgdiddddiqueryadapterinfo",
        Route::Adapter(handle_query_adapter_info),
    ),
    (
        "ntgdiddddicreatedevice",
        Route::Adapter(handle_create_device),
    ),
    (
        "ntgdiddddidestroydevice",
        Route::Adapter(handle_destroy_device),
    ),
    (
        "ntgdiddddiquerystatistics",
        Route::Adapter(handle_query_statistics),
    ),
    (
        "ntgdiddddigetdisplaymodelist",
        Route::Adapter(handle_get_display_mode_list),
    ),
];

/// What WIE claims about its adapter, read live from the Metal device.
struct AdapterInfo {
    /// The device's own name, as `dxcore` reports it.
    name: String,
    /// The largest buffer the device can back — the budget a driver probes for.
    memory: u64,
}

/// The process-wide Metal device's identity, or the headless fallback.
fn adapter_info() -> AdapterInfo {
    #[cfg(target_os = "macos")]
    if let Some(gpu) = crate::gpu::shared_gpu() {
        let device = gpu.device();
        return AdapterInfo {
            name: format!("{} (WIE Metal)", device.name()),
            memory: device.max_buffer_length(),
        };
    }
    AdapterInfo {
        name: FALLBACK_ADAPTER_NAME.to_owned(),
        memory: FALLBACK_ADAPTER_MEMORY,
    }
}

/// Write one `D3DKMT_ADAPTERINFO` at `address`, and return the next entry's
/// address.
fn write_adapter_info(ctx: &mut HandlerContext<'_>, address: u64) -> Result<u64> {
    let engine = &mut *ctx.engine;
    write_u32(engine, address, ADAPTER_HANDLE)?;
    write_u32(
        engine,
        checked_address(address, ADAPTERINFO_LUID, "ADAPTERINFO_LUID"),
        ADAPTER_LUID_LOW,
    )?;
    write_u32(
        engine,
        checked_address(address, ADAPTERINFO_LUID + 4, "ADAPTERINFO_LUID + 4"),
        ADAPTER_LUID_HIGH,
    )?;
    write_u32(
        engine,
        checked_address(address, ADAPTERINFO_SOURCES, "ADAPTERINFO_SOURCES"),
        PRESENT_SOURCE_COUNT,
    )?;
    // A single-device desktop needs no precise present regions.
    write_u32(
        engine,
        checked_address(
            address,
            ADAPTERINFO_PRECISE_PRESENT,
            "ADAPTERINFO_PRECISE_PRESENT",
        ),
        0,
    )?;
    Ok(checked_address(
        address,
        ADAPTERINFO_SIZE,
        "ADAPTERINFO_SIZE",
    ))
}

/// `NtGdiDdDDIOpenAdapterFromLuid(D3DKMT_OPENADAPTERFROMLUID *desc)`
fn handle_open_adapter_from_luid(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let descriptor = ctx.engine.read_rcx()?;
    if descriptor == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let info = adapter_info();
    let handle_field = checked_address(
        descriptor,
        OPENADAPTERFROMLUID_HADAPTER,
        "OPENADAPTERFROMLUID_HADAPTER",
    );
    write_u32(&mut *ctx.engine, handle_field, ADAPTER_HANDLE)?;
    tracing::debug!(
        target: "wie_win32u",
        adapter = %info.name,
        memory = info.memory,
        "NtGdiDdDDIOpenAdapterFromLuid"
    );
    ctx.finish(STATUS_SUCCESS)
}

/// `NtGdiDdDDIOpenAdapterFromHdc(D3DKMT_OPENADAPTERFROMHDC *desc)` — the
/// handle, the LUID, and the present source the DC belongs to.
fn handle_open_adapter_from_hdc(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let descriptor = ctx.engine.read_rcx()?;
    if descriptor == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let engine = &mut *ctx.engine;
    write_u32(
        engine,
        checked_address(
            descriptor,
            OPENADAPTERFROMHDC_HADAPTER,
            "OPENADAPTERFROMHDC_HADAPTER",
        ),
        ADAPTER_HANDLE,
    )?;
    write_u32(
        engine,
        checked_address(
            descriptor,
            OPENADAPTERFROMHDC_LUID,
            "OPENADAPTERFROMHDC_LUID",
        ),
        ADAPTER_LUID_LOW,
    )?;
    write_u32(
        engine,
        checked_address(
            descriptor,
            OPENADAPTERFROMHDC_LUID + 4,
            "OPENADAPTERFROMHDC_LUID + 4",
        ),
        ADAPTER_LUID_HIGH,
    )?;
    write_u32(
        engine,
        checked_address(
            descriptor,
            OPENADAPTERFROMHDC_VIDPNSOURCE,
            "OPENADAPTERFROMHDC_VIDPNSOURCE",
        ),
        0,
    )?;
    ctx.finish(STATUS_SUCCESS)
}

/// `NtGdiDdDDIEnumAdapters(D3DKMT_ENUMADAPTERS *desc)` — `NumAdapters` is the
/// caller's capacity on the way in and the filled count on the way out.
fn handle_enum_adapters(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let descriptor = ctx.engine.read_rcx()?;
    if descriptor == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let capacity = read_u32(&mut *ctx.engine, descriptor).context("read NumAdapters")?;
    if capacity == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    write_adapter_info(
        ctx,
        checked_address(descriptor, ENUMADAPTERS_ADAPTERS, "ENUMADAPTERS_ADAPTERS"),
    )?;
    write_u32(&mut *ctx.engine, descriptor, 1)?;
    ctx.finish(STATUS_SUCCESS)
}

/// `NtGdiDdDDIEnumAdapters2(D3DKMT_ENUMADAPTERS2 *desc)` — a NULL `pAdapters`
/// is the count query, which reports one adapter without writing any entry.
fn handle_enum_adapters2(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let descriptor = ctx.engine.read_rcx()?;
    if descriptor == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let capacity = read_u32(&mut *ctx.engine, descriptor).context("read NumAdapters")?;
    let adapters = read_u64(
        &mut *ctx.engine,
        checked_address(
            descriptor,
            ENUMADAPTERS2_PADAPTERS,
            "ENUMADAPTERS2_PADAPTERS",
        ),
    )
    .context("read pAdapters")?;
    if adapters == 0 {
        write_u32(&mut *ctx.engine, descriptor, 1)?;
        return ctx.finish(STATUS_SUCCESS);
    }
    if capacity == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    write_adapter_info(ctx, adapters)?;
    write_u32(&mut *ctx.engine, descriptor, 1)?;
    ctx.finish(STATUS_SUCCESS)
}

/// `NtGdiDdDDICloseAdapter(const D3DKMT_CLOSEADAPTER *desc)`
fn handle_close_adapter(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let descriptor = ctx.engine.read_rcx()?;
    if descriptor == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let adapter = read_u32(
        &mut *ctx.engine,
        checked_address(descriptor, CLOSEADAPTER_HADAPTER, "CLOSEADAPTER_HADAPTER"),
    )
    .context("read hAdapter")?;
    if adapter != ADAPTER_HANDLE {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    // The adapter is the process-wide Metal device, so there is nothing to free.
    ctx.finish(STATUS_SUCCESS)
}

/// `NtGdiDdDDIQueryAdapterInfo(D3DKMT_QUERYADAPTERINFO *desc)`
pub(crate) fn handle_query_adapter_info(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let descriptor = ctx.engine.read_rcx()?;
    if descriptor == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let adapter = read_u32(&mut *ctx.engine, descriptor).context("read hAdapter")?;
    if adapter != ADAPTER_HANDLE {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let query_type = read_u32(
        &mut *ctx.engine,
        checked_address(descriptor, QUERYADAPTERINFO_TYPE, "QUERYADAPTERINFO_TYPE"),
    )
    .context("read query type")?;
    let data = read_u64(
        &mut *ctx.engine,
        checked_address(descriptor, QUERYADAPTERINFO_DATA, "QUERYADAPTERINFO_DATA"),
    )
    .context("read pPrivateDriverData")?;
    let data_size = u64::from(
        read_u32(
            &mut *ctx.engine,
            checked_address(
                descriptor,
                QUERYADAPTERINFO_DATA_SIZE,
                "QUERYADAPTERINFO_DATA_SIZE",
            ),
        )
        .context("read PrivateDriverDataSize")?,
    );
    match query_type {
        KMTQAITYPE_GETSEGMENTSIZE => {
            if data == 0 || data_size < 8 {
                return ctx.finish(STATUS_INVALID_PARAMETER);
            }
            let memory = adapter_info().memory;
            write_u64(&mut *ctx.engine, data, memory)?;
            ctx.finish(STATUS_SUCCESS)
        }
        KMTQAITYPE_CHECKDRIVERUPDATESTATUS => {
            if data == 0 || data_size < 4 {
                return ctx.finish(STATUS_INVALID_PARAMETER);
            }
            // No driver updates are pending for a builtin adapter.
            write_u32(&mut *ctx.engine, data, 0)?;
            ctx.finish(STATUS_SUCCESS)
        }
        KMTQAITYPE_DRIVERVERSION => {
            if data == 0 || data_size < 4 {
                return ctx.finish(STATUS_INVALID_PARAMETER);
            }
            write_u32(&mut *ctx.engine, data, KMT_DRIVERVERSION_WDDM_3_1)?;
            ctx.finish(STATUS_SUCCESS)
        }
        other => {
            tracing::debug!(
                target: "wie_win32u",
                query_type = other,
                "NtGdiDdDDIQueryAdapterInfo type not handled"
            );
            ctx.finish(STATUS_NOT_IMPLEMENTED)
        }
    }
}

/// `NtGdiDdDDICreateDevice(D3DKMT_CREATEDEVICE *desc)`
fn handle_create_device(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let descriptor = ctx.engine.read_rcx()?;
    if descriptor == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let adapter = read_u32(&mut *ctx.engine, descriptor).context("read hAdapter")?;
    if adapter != ADAPTER_HANDLE {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    write_u32(
        &mut *ctx.engine,
        checked_address(descriptor, CREATEDEVICE_HDEVICE, "CREATEDEVICE_HDEVICE"),
        DEVICE_HANDLE,
    )?;
    ctx.finish(STATUS_SUCCESS)
}

/// `NtGdiDdDDIDestroyDevice(const D3DKMT_DESTROYDEVICE *desc)`
fn handle_destroy_device(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let descriptor = ctx.engine.read_rcx()?;
    if descriptor == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let device = read_u32(
        &mut *ctx.engine,
        checked_address(descriptor, DESTROYDEVICE_HDEVICE, "DESTROYDEVICE_HDEVICE"),
    )
    .context("read hDevice")?;
    if device != DEVICE_HANDLE {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    ctx.finish(STATUS_SUCCESS)
}

/// `NtGdiDdDDIQueryStatistics(D3DKMT_QUERYSTATISTICS *stats)` — success with
/// nothing written, matching Wine (see the module docs).
fn handle_query_statistics(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _statistics = ctx.engine.read_rcx()?;
    tracing::debug!(
        target: "wie_win32u",
        "NtGdiDdDDIQueryStatistics accepted without statistics"
    );
    ctx.finish(STATUS_SUCCESS)
}

/// `NtGdiDdDDIGetDisplayModeList(D3DKMT_GETDISPLAYMODELIST *desc)`
///
/// Reports the session's own desktop mode, so a guest that picks a mode from
/// this list lands on the geometry `GetSystemMetrics` and `GetDeviceCaps`
/// already report.
fn handle_get_display_mode_list(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let descriptor = ctx.engine.read_rcx()?;
    if descriptor == 0 {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let adapter = read_u32(&mut *ctx.engine, descriptor).context("read hAdapter")?;
    if adapter != ADAPTER_HANDLE {
        return ctx.finish(STATUS_INVALID_PARAMETER);
    }
    let capacity = read_u32(
        &mut *ctx.engine,
        checked_address(
            descriptor,
            GETDISPLAYMODELIST_MODE_COUNT,
            "GETDISPLAYMODELIST_MODE_COUNT",
        ),
    )
    .context("read ModeCount")?;
    let modes = read_u64(
        &mut *ctx.engine,
        checked_address(
            descriptor,
            GETDISPLAYMODELIST_MODES,
            "GETDISPLAYMODELIST_MODES",
        ),
    )
    .context("read pModeList")?;
    if modes == 0 || capacity == 0 {
        // The count query: one mode is available.
        write_u32(
            &mut *ctx.engine,
            checked_address(
                descriptor,
                GETDISPLAYMODELIST_MODE_COUNT,
                "GETDISPLAYMODELIST_MODE_COUNT",
            ),
            1,
        )?;
        return ctx.finish(STATUS_SUCCESS);
    }
    let width = u32::try_from(ctx.state.display.width).unwrap_or(0);
    let height = u32::try_from(ctx.state.display.height).unwrap_or(0);
    let engine = &mut *ctx.engine;
    write_u32(
        engine,
        checked_address(modes, DISPLAYMODE_WIDTH, "DISPLAYMODE_WIDTH"),
        width,
    )?;
    write_u32(
        engine,
        checked_address(modes, DISPLAYMODE_HEIGHT, "DISPLAYMODE_HEIGHT"),
        height,
    )?;
    write_u32(
        engine,
        checked_address(modes, DISPLAYMODE_FORMAT, "DISPLAYMODE_FORMAT"),
        D3DDDIFMT_X8R8G8B8,
    )?;
    write_u32(
        engine,
        checked_address(modes, DISPLAYMODE_REFRESH, "DISPLAYMODE_REFRESH"),
        MODE_REFRESH_HZ,
    )?;
    write_u32(
        engine,
        checked_address(
            modes,
            DISPLAYMODE_REFRESH_DENOMINATOR,
            "DISPLAYMODE_REFRESH_DENOMINATOR",
        ),
        1,
    )?;
    write_u32(
        engine,
        checked_address(
            modes,
            DISPLAYMODE_REFRESH_NUMERATOR,
            "DISPLAYMODE_REFRESH_NUMERATOR",
        ),
        MODE_REFRESH_HZ,
    )?;
    write_u32(
        engine,
        checked_address(
            modes,
            DISPLAYMODE_SCANLINE_ORDER,
            "DISPLAYMODE_SCANLINE_ORDER",
        ),
        D3DDDI_SCANLINEORDERING_PROGRESSIVE,
    )?;
    write_u32(
        engine,
        checked_address(
            descriptor,
            GETDISPLAYMODELIST_MODE_COUNT,
            "GETDISPLAYMODELIST_MODE_COUNT",
        ),
        1,
    )?;
    tracing::debug!(
        target: "wie_win32u",
        width,
        height,
        "NtGdiDdDDIGetDisplayModeList"
    );
    ctx.finish(STATUS_SUCCESS)
}
