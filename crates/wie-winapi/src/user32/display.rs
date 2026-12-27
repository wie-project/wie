use super::{
    DISPLAY_DEVICE_ATTACHED_TO_DESKTOP, DISPLAY_DEVICE_PRIMARY_DEVICE, FAKE_DEVICE_CONTEXT_HANDLE,
    FAKE_MONITOR_HANDLE, HandlerContext, Result, WinApiHandlerResult, checked_address,
    write_guest_fixed_ansi, write_guest_fixed_utf16, write_guest_u32,
};
use crate::monitors::{Monitor, Rect};
use crate::state::DisplayMetrics;
use crate::win64_args::{ArgReg, read_arg};

pub(crate) fn write_monitor_info(
    engine: &mut dyn wie_cpu::CpuEngine,
    monitor_info_va: u64,
    (handle, monitor): (u64, Monitor),
    wide: bool,
) -> Result<()> {
    if monitor_info_va == 0 {
        return Ok(());
    }

    // MONITORINFO:
    // DWORD cbSize;    offset 0
    // RECT  rcMonitor; offset 4
    // RECT  rcWork;    offset 20
    // DWORD dwFlags;   offset 36
    //
    // MONITORINFOEXA/W has the same prefix plus szDevice[32] at offset 40.
    // cbSize is the caller's input, never rewritten: it selects the variant.
    let cb_size = super::read_u32(engine, monitor_info_va)?;

    for (offset, rect) in [(4, monitor.rect), (20, monitor.work)] {
        let at = checked_address(monitor_info_va, offset, "MONITORINFO");
        super::write_window_rect(engine, at, rect.0, rect.1, rect.2, rect.3)?;
    }

    // MONITORINFOF_PRIMARY
    let primary = u32::from(handle == FAKE_MONITOR_HANDLE);
    write_guest_u32(
        engine,
        checked_address(monitor_info_va, 36, "dwFlags"),
        primary,
    )?;

    // Qt passes szDevice to CreateDC to get the screen's DPI; an empty name
    // used to hand it a print DC (300 DPI).
    let device = checked_address(monitor_info_va, 40, "szDevice");
    let name = device_name(handle - FAKE_MONITOR_HANDLE);
    if wide && cb_size >= 104 {
        write_guest_fixed_utf16(engine, device, 32, &name)?;
    } else if !wide && cb_size >= 72 {
        write_guest_fixed_ansi(engine, device, 32, name.as_bytes())?;
    }

    Ok(())
}
/// The `szDevice` of a display, counted from 0.
fn device_name(index: u64) -> String {
    format!(r"\\.\DISPLAY{}", index + 1)
}

/// The display a device name stands for; the primary one for NULL.
pub(crate) fn named_monitor(
    engine: &mut dyn wie_cpu::CpuEngine,
    display: &DisplayMetrics,
    name_va: u64,
    wide: bool,
) -> Result<Option<Monitor>> {
    if name_va == 0 {
        return Ok(display.monitor(FAKE_MONITOR_HANDLE));
    }
    let name = crate::guest_string::read_arg_string(engine, name_va, wide)?;
    Ok(display
        .monitors()
        .find(|(handle, _)| name.eq_ignore_ascii_case(&device_name(handle - FAKE_MONITOR_HANDLE)))
        .map(|(_, monitor)| monitor))
}

/// `SM_*` lengths that grow with the DPI: scroll bars, icons, cursors, captions,
/// menus and the sizes made of them. Borders, the slop of a drag and counts do
/// not, and the desktop has its own size.
const fn grows_with_dpi(metric_index: u64) -> bool {
    matches!(
        metric_index,
        2..=4 | 9..=15 | 20 | 21 | 28..=31 | 34 | 35 | 38 | 39 | 49..=55 | 57 | 58 | 71 | 72
    )
}

/// What `GetSystemMetrics` answers.
#[must_use]
pub fn system_metric(metric_index: u64, display: &DisplayMetrics, dpi: u32) -> u64 {
    let base = fake_system_metric(metric_index, display);
    if !grows_with_dpi(metric_index) {
        return base;
    }
    let length = i32::try_from(base).unwrap_or(i32::MAX);
    u64::try_from(crate::dpi::scaled_to(length, dpi)).unwrap_or(base)
}

fn fake_system_metric(metric_index: u64, display: &DisplayMetrics) -> u64 {
    // Standard SM_* values for the session's DisplayMetrics desktop (matches
    // GetDeviceCaps HORZRES/VERTRES). Identical return values are merged into
    // one arm (clippy match_same_arms); every metric whose real value is 0
    // (SM_DEBUG, SM_SWAPBUTTON, SM_CYKANJIWINDOW, SM_PENWINDOWS, SM_DBCSENABLED,
    // SM_SECURE, SM_CLEANBOOT, SM_SHOWSOUNDS, SM_SLOWMACHINE, SM_MIDEASTENABLED,
    // SM_MENUDROPALIGNMENT, SM_ARRANGE, SM_NETWORK, SM_XIMSCREEN, …) falls
    // through to `_ => 0`, matching Windows' behavior for invalid SM_* too.
    let width = display.width_metric();
    let height = display.height_metric();

    match metric_index {
        // SM_CXSCREEN / SM_CXFULLSCREEN / SM_CXMAXTRACK / SM_CXMAXIMIZED
        0 | 16 | 59 | 61 => width,

        // SM_CYSCREEN / SM_CYMAXTRACK
        1 | 60 => height,

        // SM_XVIRTUALSCREEN / SM_YVIRTUALSCREEN / SM_CXVIRTUALSCREEN /
        // SM_CYVIRTUALSCREEN: an `int`, negative for a display on the left.
        76..=79 => {
            let (left, top, right, bottom) = display.virtual_screen();
            let value = match metric_index {
                76 => left,
                77 => top,
                78 => right.saturating_sub(left),
                _ => bottom.saturating_sub(top),
            };
            u64::from(value.cast_unsigned())
        }

        // SM_CMONITORS
        80 => display.monitors().count() as u64,

        // SM_CYFULLSCREEN / SM_CYMAXIMIZED — no emulated taskbar, so the
        // maximized height equals the full display height (the old −40 px
        // taskbar heuristic is gone; nothing asserts it).
        17 | 62 => height,

        // SM_CXVSCROLL / SM_CYHSCROLL / SM_CYVTHUMB / SM_CXHTHUMB /
        // SM_CYVSCROLL / SM_CXHSCROLL
        2 | 3 | 9 | 10 | 20 | 21 => 17,

        // SM_CYCAPTION
        4 => 23,

        // SM_CXBORDER / SM_CYBORDER / SM_MOUSEPRESENT / SM_MOUSEWHEELPRESENT /
        // SM_SAMEDISPLAYFORMAT
        5 | 6 | 19 | 75 | 81 => 1,

        // SM_CXDLGFRAME / SM_CYDLGFRAME (aliases SM_CXFIXEDFRAME /
        // SM_CYFIXEDFRAME) / SM_CXFRAME / SM_CYFRAME (aliases SM_CXSIZEFRAME /
        // SM_CYSIZEFRAME) / SM_CXDOUBLECLK / SM_CYDOUBLECLK / SM_CXDRAG /
        // SM_CYDRAG
        7 | 8 | 32 | 33 | 36 | 37 | 68 | 69 => 4,

        // SM_CXICON / SM_CYICON / SM_CXCURSOR / SM_CYCURSOR
        11..=14 => 32,

        // SM_CYMENU
        15 => 20,

        // SM_CXMIN / SM_CXMINTRACK
        28 | 34 => 112,

        // SM_CYMIN / SM_CYMINTRACK / SM_CYMINIMIZED
        29 | 35 | 58 => 27,

        // SM_CXSIZE / SM_CYSIZE / SM_CYSMCAPTION / SM_CXMENUSIZE / SM_CYMENUSIZE
        30 | 31 | 51 | 54 | 55 => 18,

        // SM_CXICONSPACING / SM_CYICONSPACING
        38 | 39 => 75,

        // SM_CMOUSEBUTTONS (typical 5-button mouse)
        43 => 5,

        // SM_CXEDGE / SM_CYEDGE
        45 | 46 => 2,

        // SM_CXSMICON / SM_CYSMICON
        49 | 50 => 16,

        // SM_CXSMSIZE / SM_CYSMSIZE
        52 | 53 => 12,

        // SM_CXMENUCHECK / SM_CYMENUCHECK
        71 | 72 => 13,

        // SM_CXMINIMIZED
        57 => 160,

        // Zero-valued and unknown metrics.
        _ => 0,
    }
}
/// Handles `USER32.dll!GetSystemMetrics`.
pub fn handle_get_system_metrics(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let metric_index = read_arg(engine, ArgReg::Rcx, "GetSystemMetrics")?;

    let display = ctx.state.display;
    let return_value = system_metric(metric_index, &display, crate::dpi::dpi());

    ctx.finish(return_value)
}
/// The `HMONITOR` for `rect`, or for nothing known; `flags` say what to answer
/// when no display shows it.
fn monitor_for(display: &DisplayMetrics, rect: Option<Rect>, flags: u64) -> u64 {
    const MONITOR_DEFAULTTOPRIMARY: u64 = 1;
    const MONITOR_DEFAULTTONEAREST: u64 = 2;
    let shown = rect.and_then(|rect| display.monitor_showing(rect));
    match (shown, flags & 0xffff_ffff, rect) {
        (Some((handle, _)), _, _) => handle,
        (None, MONITOR_DEFAULTTONEAREST, Some(rect)) => display.nearest_monitor(rect).0,
        (None, MONITOR_DEFAULTTOPRIMARY | MONITOR_DEFAULTTONEAREST, _) => FAKE_MONITOR_HANDLE,
        _ => 0,
    }
}

/// Handles dynamic `USER32.dll!MonitorFromWindow`.
pub fn handle_monitor_from_window(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let window_handle = read_arg(engine, ArgReg::Rcx, "MonitorFromWindow")?;
    let flags = read_arg(engine, ArgReg::Rdx, "MonitorFromWindow")?;
    let rect = super::window::screen_rect(ctx.state, window_handle);
    let monitor = monitor_for(&ctx.state.display, rect, flags);
    ctx.finish(monitor)
}
/// Handles dynamic `USER32.dll!GetMonitorInfoA`.
pub fn handle_get_monitor_info_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let monitor_handle = read_arg(engine, ArgReg::Rcx, "GetMonitorInfoA")?;

    let monitor_info_va = read_arg(engine, ArgReg::Rdx, "GetMonitorInfoA")?;

    let monitor = ctx.state.display.monitor(monitor_handle);
    let Some(monitor) = monitor.filter(|_| monitor_info_va != 0) else {
        return ctx.finish(0);
    };
    write_monitor_info(engine, monitor_info_va, (monitor_handle, monitor), false)?;
    ctx.finish(1)
}
/// Handles dynamic `USER32.dll!GetMonitorInfoW`.
pub fn handle_get_monitor_info_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let monitor_handle = read_arg(engine, ArgReg::Rcx, "GetMonitorInfoW")?;

    let monitor_info_va = read_arg(engine, ArgReg::Rdx, "GetMonitorInfoW")?;

    let monitor = ctx.state.display.monitor(monitor_handle);
    let Some(monitor) = monitor.filter(|_| monitor_info_va != 0) else {
        return ctx.finish(0);
    };
    write_monitor_info(engine, monitor_info_va, (monitor_handle, monitor), true)?;
    ctx.finish(1)
}
/// Handles dynamic `USER32.dll!MonitorFromRect`.
pub fn handle_monitor_from_rect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let rect_va = read_arg(engine, ArgReg::Rcx, "MonitorFromRect")?;
    let flags = read_arg(engine, ArgReg::Rdx, "MonitorFromRect")?;
    let rect = read_rect(engine, rect_va)?;
    ctx.finish(monitor_for(&ctx.state.display, rect, flags))
}
/// Handles dynamic `USER32.dll!MonitorFromPoint`.
pub fn handle_monitor_from_point(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    // A `POINT` by value: x in the low half, y in the high one.
    let point = read_arg(engine, ArgReg::Rcx, "MonitorFromPoint")?;
    let flags = read_arg(engine, ArgReg::Rdx, "MonitorFromPoint")?;
    let (x, y) = (point as u32 as i32, (point >> 32) as u32 as i32);
    let monitor = monitor_for(&ctx.state.display, Some((x, y, x, y)), flags);
    ctx.finish(monitor)
}
fn read_rect(engine: &mut dyn wie_cpu::CpuEngine, at: u64) -> Result<Option<Rect>> {
    if at == 0 {
        return Ok(None);
    }
    let mut sides = [0; 4];
    for (side, offset) in sides.iter_mut().zip([0, 4, 8, 12]) {
        *side = super::read_i32(engine, checked_address(at, offset, "RECT"))?;
    }
    let [left, top, right, bottom] = sides;
    Ok(Some((left, top, right, bottom)))
}

/// An `EnumDisplayMonitors` whose callback has displays left to see.
#[derive(Debug, Clone)]
pub struct MonitorWalk {
    id: u64,
    callback: u64,
    data: u64,
    /// The `RECT` the callback is given.
    rect_va: u64,
    /// Last one first.
    left: Vec<(u64, Monitor)>,
}

impl MonitorWalk {
    /// The callback for the next display; `None` when there is none left.
    fn next(
        &mut self,
        engine: &mut dyn wie_cpu::CpuEngine,
    ) -> Result<Option<super::GuestCallbackRequest>> {
        let Some((handle, monitor)) = self.left.pop() else {
            return Ok(None);
        };
        if self.rect_va != 0 {
            let (left, top, right, bottom) = monitor.rect;
            super::write_window_rect(engine, self.rect_va, left, top, right, bottom)?;
        }
        // RCX = hMonitor, RDX = hdcMonitor, R8 = lprcMonitor, R9 = dwData; the
        // callback's BOOL is what `EnumDisplayMonitors` answers.
        Ok(Some(super::GuestCallbackRequest {
            callback_address: self.callback,
            window_handle: handle,
            message: u32::try_from(FAKE_DEVICE_CONTEXT_HANDLE).unwrap_or(0),
            word_parameter: self.rect_va,
            long_parameter: self.data,
            unicode: true,
            outer_return: super::OuterReturn::Passthrough,
        }))
    }
}

/// Handles dynamic `USER32.dll!EnumDisplayMonitors`.
///
/// SDL2 finds its displays through this: without a callback, its video driver
/// fails with "No displays available".
pub fn handle_enum_display_monitors(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _device_context = read_arg(engine, ArgReg::Rcx, "EnumDisplayMonitors")?;
    let clip_va = read_arg(engine, ArgReg::Rdx, "EnumDisplayMonitors")?;
    let callback = read_arg(engine, ArgReg::R8, "EnumDisplayMonitors")?;
    let data = read_arg(engine, ArgReg::R9, "EnumDisplayMonitors")?;
    if callback == 0 {
        // Invalid; success cannot crash a caller.
        return ctx.finish(1);
    }
    let clip = read_rect(engine, clip_va)?;
    let state = &mut *ctx.state;
    let mut left: Vec<_> = state
        .display
        .monitors()
        .filter(|(_, monitor)| clip.is_none_or(|clip| crate::monitors::meets(monitor.rect, clip)))
        .collect();
    left.reverse();
    let rect_va = state
        .heap_state
        .heap
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .alloc_coherent(engine, 16);
    let window_state = state.window_state();
    window_state.monitor_walks_started += 1;
    let mut walk = MonitorWalk {
        id: WALK_IDS | window_state.monitor_walks_started,
        callback,
        data,
        rect_va,
        left,
    };
    let Some(request) = walk.next(engine)? else {
        return ctx.finish(1);
    };
    let enumeration_id = walk.id;
    window_state.monitor_walks.push(walk);
    Err(super::WinApiControlSignal::EnumerationCallbackRequested {
        request,
        enumeration_id,
    }
    .into())
}

/// Sets the ids of these walks apart from those of the window, font and
/// DirectInput enumerations, which the runtime continues through the same door.
const WALK_IDS: u64 = 1 << 61;

/// Whether the enumeration `id` walks the displays. Its callback takes a
/// pointer in R8, where a font callback takes 32 bits.
pub fn walks_displays(id: u64) -> bool {
    id & WALK_IDS != 0
}

/// The next callback of the walk `id`, or `None` at its end.
///
/// shortcut: a walk whose callback said "stop" stays in the list, some bytes
/// each; drop it there once the runtime reports a stop.
pub(crate) fn advance_enumeration(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut crate::WinApiState,
    id: u64,
) -> Result<Option<super::GuestCallbackRequest>> {
    if !walks_displays(id) {
        return Ok(None);
    }
    let walks = &mut state.window_state().monitor_walks;
    let Some(at) = walks.iter().position(|walk| walk.id == id) else {
        return Ok(None);
    };
    let next = walks[at].next(engine)?;
    if next.is_none() {
        drop(walks.remove(at));
    }
    Ok(next)
}
/// Handles dynamic `USER32.dll!EnumDisplayDevicesA`.
pub fn handle_enum_display_devices_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _device_name_va = read_arg(engine, ArgReg::Rcx, "EnumDisplayDevicesA")?;

    let device_index = read_arg(engine, ArgReg::Rdx, "EnumDisplayDevicesA")?;

    let display_device_va = read_arg(engine, ArgReg::R8, "EnumDisplayDevicesA")?;

    let _flags = read_arg(engine, ArgReg::R9, "EnumDisplayDevicesA")?;

    let index = device_index & 0xffff_ffff;
    let count = ctx.state.display.monitors().count() as u64;
    let success = index < count && display_device_va != 0;
    let name = device_name(index);
    let primary = if index == 0 {
        DISPLAY_DEVICE_PRIMARY_DEVICE
    } else {
        0
    };

    if success {
        // DISPLAY_DEVICEA:
        // DWORD cb;                 offset 0
        // CHAR  DeviceName[32];     offset 4
        // CHAR  DeviceString[128];  offset 36
        // DWORD StateFlags;         offset 164
        // CHAR  DeviceID[128];      offset 168
        // CHAR  DeviceKey[128];     offset 296
        write_guest_u32(engine, display_device_va, 424)?;

        write_guest_fixed_ansi(
            engine,
            checked_address(display_device_va, 4, "DeviceName"),
            32,
            name.as_bytes(),
        )?;

        write_guest_fixed_ansi(
            engine,
            checked_address(display_device_va, 36, "DeviceString"),
            128,
            b"Generic Display",
        )?;

        write_guest_u32(
            engine,
            checked_address(display_device_va, 164, "StateFlags"),
            DISPLAY_DEVICE_ATTACHED_TO_DESKTOP | primary,
        )?;

        write_guest_fixed_ansi(
            engine,
            checked_address(display_device_va, 168, "DeviceID"),
            128,
            b"MONITOR\\WIE\\DISPLAY1",
        )?;

        write_guest_fixed_ansi(
            engine,
            checked_address(display_device_va, 296, "DeviceKey"),
            128,
            b"\\Registry\\Machine\\System\\CurrentControlSet\\Enum\\DISPLAY\\WIE",
        )?;
    }

    let return_value = u64::from(success);

    ctx.finish(return_value)
}
/// Handles dynamic `USER32.dll!EnumDisplayDevicesW`.
pub fn handle_enum_display_devices_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _device_name_va = read_arg(engine, ArgReg::Rcx, "EnumDisplayDevicesW")?;

    let device_index = read_arg(engine, ArgReg::Rdx, "EnumDisplayDevicesW")?;

    let display_device_va = read_arg(engine, ArgReg::R8, "EnumDisplayDevicesW")?;

    let _flags = read_arg(engine, ArgReg::R9, "EnumDisplayDevicesW")?;

    let index = device_index & 0xffff_ffff;
    let count = ctx.state.display.monitors().count() as u64;
    let success = index < count && display_device_va != 0;
    let name = device_name(index);
    let primary = if index == 0 {
        DISPLAY_DEVICE_PRIMARY_DEVICE
    } else {
        0
    };

    if success {
        // DISPLAY_DEVICEW:
        // DWORD cb;                 offset 0
        // WCHAR DeviceName[32];     offset 4
        // WCHAR DeviceString[128];  offset 68
        // DWORD StateFlags;         offset 324
        // WCHAR DeviceID[128];      offset 328
        // WCHAR DeviceKey[128];     offset 584
        write_guest_u32(engine, display_device_va, 840)?;

        write_guest_fixed_utf16(
            engine,
            checked_address(display_device_va, 4, "DeviceName"),
            32,
            &name,
        )?;

        write_guest_fixed_utf16(
            engine,
            checked_address(display_device_va, 68, "DeviceString"),
            128,
            "Generic Display",
        )?;

        write_guest_u32(
            engine,
            checked_address(display_device_va, 324, "StateFlags"),
            DISPLAY_DEVICE_ATTACHED_TO_DESKTOP | primary,
        )?;

        write_guest_fixed_utf16(
            engine,
            checked_address(display_device_va, 328, "DeviceID"),
            128,
            "MONITOR\\WIE\\DISPLAY1",
        )?;

        write_guest_fixed_utf16(
            engine,
            checked_address(display_device_va, 584, "DeviceKey"),
            128,
            "\\Registry\\Machine\\System\\CurrentControlSet\\Enum\\DISPLAY\\WIE",
        )?;
    }

    let return_value = u64::from(success);

    ctx.finish(return_value)
}
/// Handles dynamic `USER32.dll!GetSystemMetricsForDpi`.
pub fn handle_get_system_metrics_for_dpi(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let metric_index = read_arg(engine, ArgReg::Rcx, "GetSystemMetricsForDpi")?;

    let dpi = read_arg(engine, ArgReg::Rdx, "GetSystemMetricsForDpi")?;

    let display = ctx.state.display;
    let dpi = u32::try_from(dpi & 0xFFFF_FFFF).unwrap_or(0);
    let dpi = if dpi == 0 { crate::dpi::dpi() } else { dpi };
    let return_value = system_metric(metric_index, &display, dpi);

    ctx.finish(return_value)
}

/// `GetDisplayConfigBufferSizes` / `QueryDisplayConfig`: deliberately
/// unsupported, and answered as such.
///
/// The `DISPLAYCONFIG_*` family describes the display-adapter topology — paths
/// from a source to a target, with mode info and per-target DPI — and WIE models
/// one synthetic 96-dpi desktop instead. Fabricating a
/// `DISPLAYCONFIG_PATH_INFO` would hand a caller geometry that matches no
/// monitor WIE reports anywhere else, so the honest answer is the documented
/// failure: a guest that needs the topology (Qt's per-monitor DPI path) falls
/// back to `EnumDisplayMonitors`, which WIE does serve.
const ERROR_NOT_SUPPORTED: u64 = 50;

/// Handles `USER32.dll!GetDisplayConfigBufferSizes` — `ERROR_NOT_SUPPORTED`.
pub fn handle_get_display_config_buffer_sizes(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _flags = engine.read_rcx()?;
    let _path_count_out = engine.read_rdx()?;
    let _mode_count_out = engine.read_r8()?;
    ctx.last_error()
        .set_process_last_error(u32::try_from(ERROR_NOT_SUPPORTED).unwrap_or(50));
    ctx.finish(ERROR_NOT_SUPPORTED)
}

/// Handles `USER32.dll!QueryDisplayConfig` — `ERROR_NOT_SUPPORTED`, for the same
/// reason as [`handle_get_display_config_buffer_sizes`].
pub fn handle_query_display_config(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.last_error()
        .set_process_last_error(u32::try_from(ERROR_NOT_SUPPORTED).unwrap_or(50));
    ctx.finish(ERROR_NOT_SUPPORTED)
}
