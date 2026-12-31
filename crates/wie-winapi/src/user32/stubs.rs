//! USER32 boot-surface stubs (Phase 2): the display/keyboard/clipboard/raw
//! input names DOOM Retro / SDL2 probe at startup. Honest minimal state where
//! cheap; no-op success where the operation has no host counterpart.

use super::{Context, HandlerContext, Result, WS_DISABLED, WinApiHandlerResult, low_i32};
use crate::capability::PresentAccess;
use crate::guest_layout::{
    LogFontA, LogFontW, NONCLIENTMETRICS_A_SIZE, NONCLIENTMETRICS_A_XP_SIZE,
    NONCLIENTMETRICS_W_SIZE, NONCLIENTMETRICS_W_XP_SIZE, NonClientMetricsA, NonClientMetricsW,
    WinPoint, default_ui_log_font_a, default_ui_log_font_w,
};
use crate::guest_memory::write_u32;
use crate::win64_args::{ArgReg, arg, read_arg};
use zerocopy::IntoBytes;

/// Win32 `ERROR_INVALID_PARAMETER` (raw-input probes return it).
const ERROR_INVALID_PARAMETER: u32 = 87;

/// Handles `USER32.dll!AttachThreadInput` — always TRUE, unconditionally.
///
/// Input queues ARE now per thread, but the queues carry no shared
/// focus/capture/keyboard-lock state, so there is nothing to merge: key state
/// already lives per window and focus is global. Returning TRUE keeps guests
/// that depend on the attachment succeeding (SDL2 asserts it).
pub fn handle_attach_thread_input(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _attach_thread = ctx.engine.read_rcx()?;
    let _attach_to = ctx.engine.read_rdx()?;
    let _attach = ctx.engine.read_r8()?;
    ctx.finish(1)
}
/// Handles `USER32.dll!BringWindowToTop` — reorders the window to the top of
/// the z-order when it exists.
pub fn handle_bring_window_to_top(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let hwnd = read_arg(engine, ArgReg::Rcx, "BringWindowToTop")?;
    if crate::user32::window::find_window(state, hwnd).is_some() {
        state.z_order_to_top(crate::handles::Hwnd::from(hwnd));
        state.window_state().restack_child(hwnd, 0);
        return ctx.finish(1);
    }
    ctx.finish(0)
}
/// Handles `USER32.dll!ChangeDisplaySettingsExW` — DISP_CHANGE_SUCCESSFUL.
pub fn handle_change_display_settings_ex_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let _device = ctx.engine.read_rcx()?;
    let _mode = ctx.engine.read_rdx()?;
    let _window = ctx.engine.read_r8()?;
    let _flags = ctx.engine.read_r9()?;
    ctx.finish(0) // DISP_CHANGE_SUCCESSFUL
}
/// Write the session's single DEVMODEW at `mode_va`.
///
/// Shared by `EnumDisplaySettingsW` and `EnumDisplaySettingsExW`, which differ
/// only in the flags word the second one takes (and WIE's one mode reports the
/// same way with or without `EDS_RAWMODE`).
fn write_devmode_w(
    engine: &mut dyn wie_cpu::CpuEngine,
    mode_va: u64,
    monitor: crate::monitors::Monitor,
) -> Result<()> {
    // DEVMODEW layout (Win64; SDL's WIN_GetDisplayModeFromDevMode / WIN_InitModes
    // reads these compiled offsets — the struct is 220 = 0xDC bytes):
    //   dmSpecVersion @0x40 (WORD), dmDriverVersion @0x42, dmSize @0x44 (WORD),
    //   dmFields @0x48 (DWORD), dmPosition @0x4C (8B), dmDisplayOrientation @0x54,
    //   dmBitsPerPel @0xA8, dmPelsWidth @0xAC, dmPelsHeight @0xB0,
    //   dmDisplayFrequency @0xB8
    const DMSPECVERSION: u16 = 0x0401;
    const DMSIZE: u16 = 220; // sizeof(DEVMODEW) on Win64
    const DM_POSITION: u32 = 0x20;
    const DM_DISPLAYORIENTATION: u32 = 0x80;
    const DM_DISPLAYFLAGS: u32 = 0x0020_0000;
    const DM_BITSPERPEL: u32 = 0x0004_0000;
    const DM_PELSWIDTH: u32 = 0x0008_0000;
    const DM_PELSHEIGHT: u32 = 0x0010_0000;
    const DM_DISPLAYFREQUENCY: u32 = 0x0040_0000;
    let (left, top, right, bottom) = monitor.rect;
    let mut buf = [0_u8; DMSIZE as usize];
    buf[0x40..0x42].copy_from_slice(&DMSPECVERSION.to_le_bytes());
    buf[0x42..0x44].copy_from_slice(&DMSPECVERSION.to_le_bytes());
    buf[0x44..0x46].copy_from_slice(&DMSIZE.to_le_bytes()); // dmSize
    let fields = DM_POSITION
        | DM_DISPLAYORIENTATION
        | DM_BITSPERPEL
        | DM_PELSWIDTH
        | DM_PELSHEIGHT
        | DM_DISPLAYFLAGS
        | DM_DISPLAYFREQUENCY;
    buf[0x48..0x4C].copy_from_slice(&fields.to_le_bytes()); // dmFields
    buf[0x4C..0x50].copy_from_slice(&left.to_le_bytes()); // dmPosition
    buf[0x50..0x54].copy_from_slice(&top.to_le_bytes());
    // dmDisplayOrientation = DMDO_DEFAULT (0).
    buf[0xA8..0xAC].copy_from_slice(&32_u32.to_le_bytes()); // dmBitsPerPel
    let pels_width = right.abs_diff(left);
    let pels_height = bottom.abs_diff(top);
    buf[0xAC..0xB0].copy_from_slice(&pels_width.to_le_bytes()); // dmPelsWidth
    buf[0xB0..0xB4].copy_from_slice(&pels_height.to_le_bytes()); // dmPelsHeight
    buf[0xB8..0xBC].copy_from_slice(&60_u32.to_le_bytes()); // dmDisplayFrequency
    engine
        .mem_write(mode_va, &buf)
        .context("failed to write DEVMODEW")
}

/// Whether `mode_index` names the one mode WIE reports.
///
/// `ENUM_CURRENT_SETTINGS` is -1 (0xFFFFFFFF) and mode 0 is the first (and only)
/// mode; `ENUM_REGISTRY_SETTINGS` (-2) and every higher index are past the end
/// of the enumeration.
fn is_reported_mode(mode_index: u64) -> bool {
    mode_index == 0 || mode_index == 0xFFFF_FFFF
}

/// Handles `USER32.dll!EnumDisplaySettingsW`.
///
/// Reports a single DEVMODE at the session's DisplayMetrics resolution @60 Hz
/// for mode 0 and `ENUM_CURRENT_SETTINGS` (-1); any other mode returns FALSE
/// (the enumeration is exhausted).
pub fn handle_enum_display_settings_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let display = ctx.state.display;
    let device = engine.read_rcx()?;
    let mode_index = read_arg(engine, ArgReg::Rdx, "EnumDisplaySettingsW")?;
    let mode_va = read_arg(engine, ArgReg::R8, "EnumDisplaySettingsW")?;
    if !is_reported_mode(mode_index) || mode_va == 0 {
        return ctx.finish(0);
    }
    let monitor = super::display::named_monitor(engine, &display, device, true)?;
    let Some(monitor) = monitor else {
        return ctx.finish(0);
    };
    write_devmode_w(engine, mode_va, monitor)?;
    ctx.finish(1)
}

/// Handles `USER32.dll!EnumDisplaySettingsExW` — the flags-taking spelling of
/// `EnumDisplaySettingsW`.
///
/// `BOOL EnumDisplaySettingsExW(LPCWSTR lpszDeviceName, DWORD iModeNum,
/// DEVMODEW *lpDevMode, DWORD dwFlags)`: `dwFlags` picks between the registry
/// mode set and the raw mode list (`EDS_RAWMODE`) or asks for the rotated mode
/// (`EDS_ROTATEDMODE`). A display that reports one unrotated mode has nothing
/// for either flag to change, so WIE answers `EnumDisplaySettingsW`'s single
/// DEVMODEW for both — the delegation `wined3d` relies on when it reads the
/// current desktop mode through this spelling.
pub fn handle_enum_display_settings_ex_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let display = ctx.state.display;
    let device = engine.read_rcx()?;
    let mode_index = read_arg(engine, ArgReg::Rdx, "EnumDisplaySettingsExW")?;
    let mode_va = read_arg(engine, ArgReg::R8, "EnumDisplaySettingsExW")?;
    let _flags = read_arg(engine, ArgReg::R9, "EnumDisplaySettingsExW")?;
    if !is_reported_mode(mode_index) || mode_va == 0 {
        return ctx.finish(0);
    }
    let monitor = super::display::named_monitor(engine, &display, device, true)?;
    let Some(monitor) = monitor else {
        return ctx.finish(0);
    };
    write_devmode_w(engine, mode_va, monitor)?;
    ctx.finish(1)
}
/// Handles `USER32.dll!EnumDisplaySettingsA` — the ANSI spelling of
/// `EnumDisplaySettingsW`.
///
/// Reports the same single DisplayMetrics-resolution@60 `DEVMODEA` for mode 0
/// and `ENUM_CURRENT_SETTINGS` (-1); any other mode returns FALSE. The fields
/// this surface writes (`dmSize`, `dmBitsPerPel`, `dmPelsWidth`,
/// `dmPelsHeight`, `dmDisplayFrequency`) are binary, not text, so the A/W
/// layouts agree here; this mirrors `EnumDisplaySettingsW` field-for-field.
pub fn handle_enum_display_settings_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let display = ctx.state.display;
    let device = engine.read_rcx()?;
    let mode_index = read_arg(engine, ArgReg::Rdx, "EnumDisplaySettingsA")?;
    let mode_va = read_arg(engine, ArgReg::R8, "EnumDisplaySettingsA")?;
    // ENUM_CURRENT_SETTINGS is -1 (0xFFFFFFFF); ENUM_REGISTRY_SETTINGS is -2.
    if (mode_index != 0 && mode_index != 0xFFFF_FFFF) || mode_va == 0 {
        return ctx.finish(0);
    }
    let monitor = super::display::named_monitor(engine, &display, device, false)?;
    let Some(monitor) = monitor else {
        return ctx.finish(0);
    };
    // DEVMODEA layout (Win64; the ANSI struct's CHAR name fields are half the
    // W width, so every offset after dmDeviceName is 0x20 less than DEVMODEW;
    // the struct is 156 = 0x9C bytes):
    //   dmSpecVersion @0x20, dmDriverVersion @0x22, dmSize @0x24 (WORD),
    //   dmFields @0x28 (DWORD), dmPosition @0x2C (8B), dmDisplayOrientation @0x34,
    //   dmBitsPerPel @0x68, dmPelsWidth @0x6C, dmPelsHeight @0x70,
    //   dmDisplayFrequency @0x78
    const DMSPECVERSION: u16 = 0x0401;
    const DMSIZE: u16 = 156; // sizeof(DEVMODEA) on Win64
    const DM_POSITION: u32 = 0x20;
    const DM_DISPLAYORIENTATION: u32 = 0x80;
    const DM_DISPLAYFLAGS: u32 = 0x0020_0000;
    const DM_BITSPERPEL: u32 = 0x0004_0000;
    const DM_PELSWIDTH: u32 = 0x0008_0000;
    const DM_PELSHEIGHT: u32 = 0x0010_0000;
    const DM_DISPLAYFREQUENCY: u32 = 0x0040_0000;
    let (left, top, right, bottom) = monitor.rect;
    let mut buf = [0_u8; DMSIZE as usize];
    buf[0x20..0x22].copy_from_slice(&DMSPECVERSION.to_le_bytes());
    buf[0x22..0x24].copy_from_slice(&DMSPECVERSION.to_le_bytes());
    buf[0x24..0x26].copy_from_slice(&DMSIZE.to_le_bytes()); // dmSize
    let fields = DM_POSITION
        | DM_DISPLAYORIENTATION
        | DM_BITSPERPEL
        | DM_PELSWIDTH
        | DM_PELSHEIGHT
        | DM_DISPLAYFLAGS
        | DM_DISPLAYFREQUENCY;
    buf[0x28..0x2C].copy_from_slice(&fields.to_le_bytes()); // dmFields
    buf[0x2C..0x30].copy_from_slice(&left.to_le_bytes()); // dmPosition
    buf[0x30..0x34].copy_from_slice(&top.to_le_bytes());
    // dmDisplayOrientation = DMDO_DEFAULT (0).
    buf[0x68..0x6C].copy_from_slice(&32_u32.to_le_bytes()); // dmBitsPerPel
    let pels_width = right.abs_diff(left);
    let pels_height = bottom.abs_diff(top);
    buf[0x6C..0x70].copy_from_slice(&pels_width.to_le_bytes()); // dmPelsWidth
    buf[0x70..0x74].copy_from_slice(&pels_height.to_le_bytes()); // dmPelsHeight
    buf[0x78..0x7C].copy_from_slice(&60_u32.to_le_bytes()); // dmDisplayFrequency
    engine
        .mem_write(mode_va, &buf)
        .context("failed to write DEVMODEA")?;
    ctx.finish(1)
}
/// Handles `USER32.dll!GetClassInfoExW` — resolves the registered class and
/// fills the `WNDCLASSEXW` from its record.
pub fn handle_get_class_info_ex_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    get_class_info_ex(ctx, true)
}

/// Handles `USER32.dll!GetClassInfoExA`.
pub fn handle_get_class_info_ex_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    get_class_info_ex(ctx, false)
}

fn get_class_info_ex(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let _instance = engine.read_rcx()?;
    let class_name_va = read_arg(engine, ArgReg::Rdx, "GetClassInfoExW")?;
    let out_va = read_arg(engine, ArgReg::R8, "GetClassInfoExW")?;
    // `MAKEINTATOM(atom)` — an atom is a value that fits in 16 bits; anything
    // larger is a guest string pointer.
    let identifier = if wide {
        super::read_window_class_identifier_w(engine, class_name_va)?
    } else {
        super::read_window_class_identifier_a(engine, class_name_va)?
    };
    let Some(record) = super::find_window_class(state, &identifier, wide).cloned() else {
        return ctx.finish(0);
    };
    if out_va != 0 {
        let class = crate::guest_layout::WndClassEx {
            cb_size: u32::try_from(core::mem::size_of::<crate::guest_layout::WndClassEx>())
                .unwrap_or(80),
            style: record.style,
            window_proc: record.window_proc,
            cb_cls_extra: 0,
            cb_wnd_extra: 0,
            instance_handle: record.instance_handle,
            icon_handle: record.icon_handle,
            cursor_handle: record.cursor_handle,
            background_brush: record.background_brush,
            menu_name: record.menu_name,
            class_name_ptr: 0,
            small_icon_handle: record.small_icon_handle,
        };
        engine
            .mem_write(out_va, class.as_bytes())
            .context("failed to write WNDCLASSEXW")?;
    }
    // The atom identifies the class for the caller's `MAKEINTATOM` comparison;
    // 1 only for a class registered with an unassigned atom.
    ctx.finish(if record.atom == 0 {
        1
    } else {
        u64::from(record.atom)
    })
}
/// Handles `USER32.dll!GetClassInfoW` — the same lookup as
/// [`handle_get_class_info_ex_w`], filling the older `WNDCLASSW` (no `cbSize`,
/// no `hIconSm`).
///
/// Both entry points must answer the same record: a guest that registers a
/// class and then re-reads it through this one would otherwise see a different
/// window procedure than the one it registered.
pub fn handle_get_class_info_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    get_class_info(ctx, true)
}

/// Handles `USER32.dll!GetClassInfoA`.
pub fn handle_get_class_info_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    get_class_info(ctx, false)
}

fn get_class_info(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let _instance = engine.read_rcx()?;
    let class_name_va = read_arg(engine, ArgReg::Rdx, "GetClassInfoW")?;
    let out_va = read_arg(engine, ArgReg::R8, "GetClassInfoW")?;
    let identifier = if wide {
        super::read_window_class_identifier_w(engine, class_name_va)?
    } else {
        super::read_window_class_identifier_a(engine, class_name_va)?
    };
    let Some(record) = super::find_window_class(state, &identifier, wide).cloned() else {
        return ctx.finish(0);
    };
    if out_va != 0 {
        let class = crate::guest_layout::WndClass {
            style: record.style,
            _pad: [0; 4],
            window_proc: record.window_proc,
            cb_cls_extra: 0,
            cb_wnd_extra: 0,
            instance_handle: record.instance_handle,
            icon_handle: record.icon_handle,
            cursor_handle: record.cursor_handle,
            background_brush: record.background_brush,
            menu_name: record.menu_name,
            class_name_ptr: 0,
        };
        engine
            .mem_write(out_va, class.as_bytes())
            .context("failed to write WNDCLASSW")?;
    }
    // Same answer as [`handle_get_class_info_ex_w`]: the atom, so the two
    // entry points identify the same class.
    ctx.finish(if record.atom == 0 {
        1
    } else {
        u64::from(record.atom)
    })
}
/// Handles `USER32.dll!GetDoubleClickTime` — the Windows default (500 ms).
pub fn handle_get_double_click_time(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(500)
}
/// `HPOWERNOTIFY` WIE hands to `RegisterPowerSettingNotification`: unique per
/// registration, and never signalled.
///
/// A real handle comes from `PowerSettingRegisterNotification`; nothing here
/// fires on a host power event, and the only thing a guest does with the value
/// is hand it back to `UnregisterPowerSettingNotification`, so a synthetic
/// handle is the honest "registered, will never notify".
static NEXT_POWER_NOTIFY_HANDLE: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0x0000_0000_7200_0001);

/// Handles `USER32.dll!RegisterPowerSettingNotification`.
///
/// `HPOWERNOTIFY RegisterPowerSettingNotification(HANDLE hRecipient, LPCGUID
/// PowerSettingGuid, DWORD Flags)` — RCX/RDX/R8. Returns a distinct non-NULL
/// handle per call, which is what a caller checks.
pub fn handle_register_power_setting_notification(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let _recipient = ctx.engine.read_rcx()?;
    let _guid = ctx.engine.read_rdx()?;
    let _flags = ctx.engine.read_r8()?;
    // A process-wide counter rather than `ProcessState` state: the value is
    // only ever compared for identity within one process, and WIE is one
    // process per host process.
    let handle = NEXT_POWER_NOTIFY_HANDLE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    ctx.finish(handle)
}

/// Handles `USER32.dll!UnregisterPowerSettingNotification` — TRUE for any
/// handle, since a registration is only ever a number here.
pub fn handle_unregister_power_setting_notification(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let _handle = ctx.engine.read_rcx()?;
    ctx.finish(1)
}

/// Handles `USER32.dll!GetKeyboardLayout` — the one installed layout, en-US.
pub fn handle_get_keyboard_layout(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _tid = ctx.engine.read_rcx()?;
    // The layout `GetKeyboardLayoutList` reports: 0 is no `HKL` at all, and a
    // caller comparing the active layout against the list finds no match.
    ctx.finish(HKL_EN_US)
}

/// Handles `USER32.dll!ActivateKeyboardLayout`.
///
/// `HKL ActivateKeyboardLayout(HKL hkl, UINT Flags)` returns the layout that
/// was active before. With one layout installed, every request — a specific
/// `HKL`, `HKL_NEXT` or `HKL_PREV` — leaves en-US active, and en-US is the
/// previous one.
pub fn handle_activate_keyboard_layout(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let _hkl = ctx.engine.read_rcx()?;
    ctx.finish(HKL_EN_US)
}

/// The one keyboard layout `GetKeyboardLayoutList` reports: `MAKELONG(0x0409,
/// 0x0409)`, the en-US layout whose LCID and language WIE reports everywhere
/// else.
///
/// An `HKL` is `MAKELONG(LanguageId, DeviceHandle)`; Qt calls this to build its
/// key map and then formats the result, so an empty list is not survivable
/// while a one-entry list is exactly a stock Windows install.
const HKL_EN_US: u64 = 0x0409_0409;

/// Handles `USER32.dll!GetKeyboardLayoutList`.
///
/// `int GetKeyboardLayoutList(int nBuff, HKL *lpList)` — RCX/RDX. Returns the
/// number of layouts copied, or the total count when `nBuff` is 0, which is the
/// size query a caller does first.
pub fn handle_get_keyboard_layout_list(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    /// One layout.
    const LAYOUT_COUNT: u64 = 1;
    let engine = &mut *ctx.engine;
    let n_buff = engine.read_rcx()? & 0xffff_ffff;
    let list_va = engine.read_rdx()?;
    if n_buff == 0 || list_va == 0 {
        return ctx.finish(LAYOUT_COUNT);
    }
    engine
        .mem_write(list_va, &HKL_EN_US.to_le_bytes())
        .context("failed to write GetKeyboardLayoutList output")?;
    ctx.finish(LAYOUT_COUNT)
}
/// Handles `USER32.dll!GetMessageExtraInfo` — no extra info.
pub fn handle_get_message_extra_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(0)
}
/// Handles `USER32.dll!GetMessageTime`: the stamp of the last message this
/// thread read. Not a constant: Chromium turns a vertical wheel into a
/// horizontal one when its time equals that of the last horizontal one.
pub fn handle_get_message_time(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let tid = ctx.state.kernel.threads.current_tid();
    let time = ctx
        .state
        .window_state()
        .last_message_time
        .get(&tid)
        .copied()
        .unwrap_or(0);
    ctx.finish(u64::from(time))
}
/// Resolve a `SetProp` / `GetProp` / `RemoveProp` property name.
///
/// The name is either a pointer to a NUL-terminated string or — the form
/// `uxtheme.dll` uses to tag a window with its theme — an atom in the low 16
/// bits (`MAKEINTATOM`), which resolves through the shared atom table exactly
/// as user32's own property store does. Without this branch an atom would be
/// dereferenced as a pointer and the read would fault.
///
/// `wide` picks the string width the caller's variant uses; the atom branch is
/// width-independent, so an A call and a W call naming the same atom address
/// the same property.
fn prop_name(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut crate::WinApiState,
    name_va: u64,
    wide: bool,
) -> Result<String> {
    // Atoms live below the smallest possible user-mode allocation.
    const ATOM_LIMIT: u64 = 0x1_0000;
    if name_va < ATOM_LIMIT {
        let atom = u16::try_from(name_va).unwrap_or(0);
        return Ok(state
            .window_state()
            .global_atoms
            .iter()
            .find(|record| record.atom == atom)
            .map(|record| record.name.clone())
            .unwrap_or_else(|| format!("#{atom}")));
    }
    if wide {
        super::read_guest_utf16_lossy(engine, name_va, 256)
    } else {
        super::read_guest_ansi_lossy(engine, name_va, 256)
    }
}

/// Handles `USER32.dll!GetPropA`.
pub fn handle_get_prop_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    get_prop(ctx, false, "GetPropA")
}
/// Handles `USER32.dll!GetPropW`.
pub fn handle_get_prop_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    get_prop(ctx, true, "GetPropW")
}
/// Shared `GetPropA/W`: the stored value, or 0 when the window has no such
/// property.
fn get_prop(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let hwnd = read_arg(engine, ArgReg::Rcx, api_name)?;
    let name_va = read_arg(engine, ArgReg::Rdx, api_name)?;
    let name = prop_name(engine, state, name_va, wide)?;
    let value = state
        .window_state()
        .window_props
        .iter()
        .find(|(h, n, _)| *h == hwnd && *n == name)
        .map(|(_, _, v)| *v)
        .unwrap_or(0);
    ctx.finish(value)
}
/// Handles `USER32.dll!GetUpdateRect` — no dirty region tracked; FALSE.
pub fn handle_get_update_rect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    // Qt's handleWmPaint drops any WM_PAINT for which this returns FALSE.
    let hwnd = ctx.engine.read_rcx()?;
    let rect_va = ctx.engine.read_rdx()?;
    let pending = crate::user32::find_window(ctx.state, hwnd).is_some_and(|window| {
        window.invalidated
            || window
                .flags
                .contains(crate::state::WindowFlags::UPDATE_PENDING)
    });
    // Only whole-client invalidation is tracked, so the update rect is the
    // client rect; an empty rect when nothing is pending, as on Windows.
    let (width, height) = if pending {
        crate::user32::window_client_size(ctx.state, hwnd)
    } else {
        (0, 0)
    };
    if rect_va != 0 {
        let rect = [0, 0, width, height];
        for (offset, value) in (0u64..).step_by(4).zip(rect) {
            write_u32(&mut *ctx.engine, rect_va + offset, value.cast_unsigned())?;
        }
    }
    ctx.finish(u64::from(pending))
}
/// Handles `USER32.dll!GetWindowLongA` — same value as `GetWindowLongPtrA`.
///
/// The ANSI variant is not a notepad import: it is what Wine's `shell32.dll`
/// calls from `DragAcceptFiles`, and the guest dies on the call if the host
/// does not answer it.
pub fn handle_get_window_long_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    crate::user32::window::handle_get_window_long_ptr_a(ctx)
}
/// Handles `USER32.dll!GetWindowLongW` — same value as `GetWindowLongPtrW`.
pub fn handle_get_window_long_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    crate::user32::window::handle_get_window_long_ptr_w(ctx)
}
/// Handles `USER32.dll!IntersectRect` — real rectangle intersection.
pub fn handle_intersect_rect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let out_va = read_arg(engine, ArgReg::Rcx, "IntersectRect")?;
    let r1_va = read_arg(engine, ArgReg::Rdx, "IntersectRect")?;
    let r2_va = read_arg(engine, ArgReg::R8, "IntersectRect")?;
    if out_va == 0 || r1_va == 0 || r2_va == 0 {
        ctx.state.process.last_error = ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    }
    let mut rect = |va: u64| -> Result<[i32; 4]> {
        let mut rect_bytes = [0_u8; 16];
        engine
            .mem_read(va, &mut rect_bytes)
            .context("failed to read RECT")?;
        let mut out = [0_i32; 4];
        for (i, chunk) in rect_bytes.chunks(4).enumerate() {
            out[i] = i32::from_le_bytes(chunk.try_into().unwrap_or([0; 4]));
        }
        Ok(out)
    };
    let r1 = rect(r1_va)?;
    let r2 = rect(r2_va)?;
    let left = r1[0].max(r2[0]);
    let top = r1[1].max(r2[1]);
    let right = r1[2].min(r2[2]);
    let bottom = r1[3].min(r2[3]);
    if left >= right || top >= bottom {
        return ctx.finish(0); // empty intersection
    }
    let mut out = [0_u8; 16];
    for (i, v) in [left, top, right, bottom].iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
    }
    engine
        .mem_write(out_va, &out)
        .context("failed to write IntersectRect result")?;
    ctx.finish(1)
}
/// Handles `USER32.dll!keybd_event` — no-op.
pub fn handle_keybd_event(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _vk = ctx.engine.read_rcx()?;
    let _scan = ctx.engine.read_rdx()?;
    let _flags = ctx.engine.read_r8()?;
    let _extra = ctx.engine.read_r9()?;
    ctx.finish(0)
}
/// Handles `USER32.dll!MapVirtualKeyW` — same mapping as `MapVirtualKeyA`: both
/// variants answer from `input::map_virtual_key`, the one `MAPVK_*` translation.
pub fn handle_map_virtual_key_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    crate::user32::input::handle_map_virtual_key_a(ctx)
}
/// Win32 `ERROR_INVALID_HANDLE`.
const ERROR_INVALID_HANDLE: u32 = 6;
/// Win32 `MWMO_WAITALL` (`MsgWaitForMultipleObjectsEx` `dwFlags`).
const MWMO_WAITALL: u32 = 0x1;

/// Handles `USER32.dll!MsgWaitForMultipleObjects` — a real wait that returns
/// when a handle is signaled, a message is available for the calling thread,
/// or the timeout expires.
///
/// Argument layout (differs from the Ex variant): `nCount`, `pHandles`,
/// `fWaitAll` (R8), `dwMilliseconds` (R9), `dwWakeMask` (stack slot 4). The
/// wake mask is accepted and not filtered — any pending input qualifies (see
/// [`WinApiState::thread_has_pending_message`]).
pub fn handle_msg_wait_for_multiple_objects(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let count = crate::kernel32::low_u32(engine.read_rcx()?, "MsgWaitForMultipleObjects count")?;
    let handles_va = engine.read_rdx()?;
    let wait_all = (engine.read_r8()? & 0xffff_ffff) != 0;
    let timeout_raw = engine.read_r9()?;
    let timeout_ms = u32::try_from(timeout_raw & u64::from(u32::MAX)).unwrap_or(0);
    // 5th argument (dwWakeMask); an unreadable slot degrades to 0.
    let wake_mask = crate::win64_args::arg(engine, 4)
        .map(|raw| u32::try_from(raw & 0xffff_ffff).unwrap_or(0))
        .unwrap_or(0);
    msg_wait_common(
        ctx,
        count,
        handles_va,
        wait_all,
        timeout_ms,
        wake_mask,
        "MsgWaitForMultipleObjects",
    )
}
/// Handles `USER32.dll!MsgWaitForMultipleObjectsEx` — same wait as
/// [`handle_msg_wait_for_multiple_objects`] with the Ex argument layout.
///
/// Layout: `nCount` (RCX), `pHandles` (RDX), `dwMilliseconds` (R8),
/// `dwWakeMask` (R9), `dwFlags` (stack slot 4). `MWMO_WAITALL` maps to
/// wait-all; `MWMO_ALERTABLE` is ignored (WIE has no APC queue — nothing can
/// ever be pending); `MWMO_INPUTAVAILABLE` is moot because WIE's message
/// availability check does not track "seen" messages.
pub fn handle_msg_wait_for_multiple_objects_ex(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let count = crate::kernel32::low_u32(engine.read_rcx()?, "MsgWaitForMultipleObjectsEx count")?;
    let handles_va = engine.read_rdx()?;
    let timeout_raw = engine.read_r8()?;
    let timeout_ms = u32::try_from(timeout_raw & u64::from(u32::MAX)).unwrap_or(0);
    let wake_mask = u32::try_from(engine.read_r9()? & u64::from(u32::MAX)).unwrap_or(0);
    const MWMO_ALERTABLE: u32 = 0x0002;
    let flags = crate::win64_args::arg(engine, 4)
        .map(|raw| u32::try_from(raw & 0xffff_ffff).unwrap_or(0))
        .unwrap_or(0);
    if flags & MWMO_ALERTABLE != 0
        && let Some(result) = crate::kernel32::apc::drain_ready_apcs(ctx)?
    {
        return Ok(result);
    }
    msg_wait_common(
        ctx,
        count,
        handles_va,
        flags & MWMO_WAITALL != 0,
        timeout_ms,
        wake_mask,
        "MsgWaitForMultipleObjectsEx",
    )
}

/// Shared body of both `MsgWaitForMultipleObjects` variants.
///
/// Check order mirrors Windows: satisfied handles first, then an available
/// message for the calling thread, then the zero-timeout answer; anything
/// else stashes the request and hands the park to the runtime
/// ([`crate::HostParkReason::MsgWaitMultiple`]), which re-checks without
/// holding the WinAPI state lock.
pub(super) fn msg_wait_common(
    ctx: &mut HandlerContext<'_>,
    count: u32,
    handles_va: u64,
    wait_all: bool,
    timeout_ms: u32,
    wake_mask: u32,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let count_usize = usize::try_from(count).unwrap_or(usize::MAX);
    // MsgWait's limit is MAXIMUM_WAIT_OBJECTS - 1 (one index is the
    // message-ready result).
    if count_usize > crate::MAXIMUM_WAIT_OBJECTS - 1 || (count > 0 && handles_va == 0) {
        state.process.last_error = ERROR_INVALID_PARAMETER;
        return crate::kernel32::ret_u64(engine, u64::from(crate::WAIT_FAILED), api_name);
    }

    let mut handles = Vec::with_capacity(count_usize);
    for i in 0..count {
        let handle_va = handles_va.wrapping_add(u64::from(i).wrapping_mul(8));
        handles.push(crate::guest_memory::read_u64(engine, handle_va)?);
    }

    // Fast path: a handle already satisfied (no host park). An empty handle
    // list is valid here — the message check below answers it.
    if !handles.is_empty() {
        let Some(targets) = state.kernel.sync.wait_targets(&handles) else {
            state.process.last_error = ERROR_INVALID_HANDLE;
            return crate::kernel32::ret_u64(engine, u64::from(crate::WAIT_FAILED), api_name);
        };
        if let Some(result) = crate::wait_multiple_step(&targets, wait_all) {
            state.process.last_error = 0;
            return crate::kernel32::ret_u64(engine, u64::from(result), api_name);
        }
    }

    // A message the caller's next PeekMessage(PM_NOREMOVE) would return.
    let tid = state.kernel.threads.current_tid();
    if state.thread_has_pending_message(tid) {
        state.process.last_error = 0;
        return crate::kernel32::ret_u64(engine, u64::from(crate::WAIT_OBJECT_0 + count), api_name);
    }

    if timeout_ms == 0 {
        state.process.last_error = 0;
        return crate::kernel32::ret_u64(engine, u64::from(crate::WAIT_TIMEOUT), api_name);
    }

    // Stash args per waiter TID; the park reason stays small/Copy. The park
    // never blocks under the shared WinAPI state lock (CLAUDE.md: threading
    // is 1:1 — the lock would stall every other host thread).
    state.kernel.sync.msg_wait.insert(
        tid,
        crate::sync_obj::MsgWaitRequest {
            handles,
            wait_all,
            timeout_ms,
            wake_mask,
        },
    );
    Err(crate::WinApiControlSignal::HostPark {
        reason: crate::HostParkReason::MsgWaitMultiple,
    }
    .into())
}

/// Handles `USER32.dll!PostThreadMessageW` — posts to the target thread's own
/// message queue (`NULL` HWND: a thread message, so no window owner applies).
///
/// Returns FALSE when `tid` is not a live guest thread, matching Windows
/// (`ERROR_INVALID_THREAD_ID`).
pub fn handle_post_thread_message_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let thread_id = read_arg(engine, ArgReg::Rcx, "PostThreadMessageW")?;
    let message_raw = read_arg(engine, ArgReg::Rdx, "PostThreadMessageW")?;
    let word_parameter = read_arg(engine, ArgReg::R8, "PostThreadMessageW")?;
    let long_parameter = read_arg(engine, ArgReg::R9, "PostThreadMessageW")?;

    let message = u32::try_from(message_raw & u64::from(u32::MAX))
        .context("PostThreadMessageW message does not fit u32")?;
    let tid = u32::try_from(thread_id).unwrap_or(0);
    if !state.kernel.threads.contains_tid(tid) {
        state.process.last_error = 1_857; // ERROR_INVALID_THREAD_ID
        return ctx.finish(0);
    }

    // Per-thread queues make this a real route-to-queue push (it used to be a
    // fake success that silently dropped the message). `push_to` stamps the
    // message and broadcasts the `MessagePosted` wake token.
    state.lock_message_queue().push_to(
        tid,
        crate::handles::Hwnd::NULL,
        message,
        word_parameter,
        long_parameter,
    )?;

    ctx.finish(1)
}
/// Handles `USER32.dll!PtInRect` — real point-in-rect test (right/bottom
/// edges are exclusive, per Win32).
pub fn handle_pt_in_rect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let rect_va = read_arg(engine, ArgReg::Rcx, "PtInRect")?;
    let x = low_i32(engine.read_rdx()?, "PtInRect x")?;
    let y = low_i32(engine.read_r8()?, "PtInRect y")?;
    let mut rect_bytes = [0_u8; 16];
    engine
        .mem_read(rect_va, &mut rect_bytes)
        .context("failed to read RECT")?;
    let mut rect_edges = [0_i32; 4];
    for (i, chunk) in rect_bytes.chunks(4).enumerate() {
        rect_edges[i] = i32::from_le_bytes(chunk.try_into().unwrap_or([0; 4]));
    }
    let inside = x >= rect_edges[0] && x < rect_edges[2] && y >= rect_edges[1] && y < rect_edges[3];
    ctx.finish(u64::from(inside))
}
/// Handles `USER32.dll!RegisterDeviceNotificationW` — returns a non-null
/// sentinel `HDEVNOTIFY` (no host device notifications are ever delivered;
/// `UnregisterDeviceNotification` accepts it). Returning NULL causes callers
/// such as Wine's `xinput1_4.dll` device-notification thread to abort before
/// signaling their startup event, deadlocking `SDL_Init`.
pub fn handle_register_device_notification_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let _recipient = ctx.engine.read_rcx()?;
    let _filter = ctx.engine.read_rdx()?;
    let _flags = ctx.engine.read_r8()?;
    ctx.finish(0x5544_0001)
}
/// Handles `USER32.dll!RegisterHotKey` — accepted, no host hotkeys installed.
pub fn handle_register_hot_key(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _hwnd = ctx.engine.read_rcx()?;
    let _id = ctx.engine.read_rdx()?;
    let _modifiers = ctx.engine.read_r8()?;
    let _vk = ctx.engine.read_r9()?;
    ctx.finish(1)
}
/// Handles `USER32.dll!RemovePropW`.
pub fn handle_remove_prop_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    remove_prop(ctx, true, "RemovePropW")
}
/// Handles `USER32.dll!RemovePropA`.
pub fn handle_remove_prop_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    remove_prop(ctx, false, "RemovePropA")
}
/// Shared `RemovePropA/W`: the removed value, or 0 when absent.
fn remove_prop(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let hwnd = read_arg(engine, ArgReg::Rcx, api_name)?;
    let name_va = read_arg(engine, ArgReg::Rdx, api_name)?;
    let name = prop_name(engine, state, name_va, wide)?;
    let props = &mut state.window_state().window_props;
    let idx = props.iter().position(|(h, n, _)| *h == hwnd && *n == name);
    match idx {
        Some(i) => {
            let (_, _, value) = props.remove(i);
            ctx.finish(value)
        }
        None => ctx.finish(0),
    }
}
/// Handles `USER32.dll!SetCursorPos` — accepted; the host cursor is not moved.
pub fn handle_set_cursor_pos(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _x = ctx.engine.read_rcx()?;
    let _y = ctx.engine.read_rdx()?;
    ctx.finish(1)
}
/// Handles `USER32.dll!SetLayeredWindowAttributes` — no-op success.
pub fn handle_set_layered_window_attributes(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let _hwnd = ctx.engine.read_rcx()?;
    let _color_key = ctx.engine.read_rdx()?;
    let _alpha = ctx.engine.read_r8()?;
    let _flags = ctx.engine.read_r9()?;
    ctx.finish(1)
}
/// Handles `USER32.dll!SetPropW`.
pub fn handle_set_prop_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    set_prop(ctx, true, "SetPropW")
}
/// Handles `USER32.dll!SetPropA`.
pub fn handle_set_prop_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    set_prop(ctx, false, "SetPropA")
}
/// Shared `SetPropA/W`: TRUE on success (the store never fails).
fn set_prop(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let hwnd = read_arg(engine, ArgReg::Rcx, api_name)?;
    let name_va = read_arg(engine, ArgReg::Rdx, api_name)?;
    let value = read_arg(engine, ArgReg::R8, api_name)?;
    let name = prop_name(engine, state, name_va, wide)?;
    let props = &mut state.window_state().window_props;
    match props.iter_mut().find(|(h, n, _)| *h == hwnd && *n == name) {
        Some(slot) => slot.2 = value,
        None => props.push((hwnd, name, value)),
    }
    ctx.finish(1)
}
/// Handles `USER32.dll!SetWindowRgn` — the region is not tracked; success.
pub fn handle_set_window_rgn(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _hwnd = ctx.engine.read_rcx()?;
    let _region = ctx.engine.read_rdx()?;
    let _redraw = ctx.engine.read_r8()?;
    ctx.finish(1)
}
/// Handles `USER32.dll!SystemParametersInfoA` / `SystemParametersInfoW` /
/// `SystemParametersInfoForDpi`.
///
/// The common GET queries SDL probes are answered honestly (work area = the
/// session's DisplayMetrics full monitor — WIE emulates no taskbar, screen
/// saver inactive); unknown actions return FALSE.
///
/// `wide` picks the struct family for the two queries that hand back a
/// `LOGFONT` (`SPI_GETNONCLIENTMETRICS`, `SPI_GETICONTITLELOGFONT`): the A and W
/// layouts differ in every embedded font, so an A caller handed the W bytes
/// would read a 92-byte font where it expects 60 and run off the end of its own
/// buffer.
pub fn handle_system_parameters_info_impl(
    ctx: &mut HandlerContext<'_>,
    wide: bool,
    dpi: u32,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let display = ctx.state.display;
    let action = read_arg(engine, ArgReg::Rcx, "SystemParametersInfo")?;
    let param = read_arg(engine, ArgReg::Rdx, "SystemParametersInfo")?;
    let value_va = read_arg(engine, ArgReg::R8, "SystemParametersInfo")?;
    let _modify = engine.read_r9()?;
    const SPI_GETWORKAREA: u64 = 0x0030;
    const SPI_GETMOUSE: u64 = 0x0003;
    const SPI_GETICONTITLELOGFONT: u64 = 0x001F;
    const SPI_GETNONCLIENTMETRICS: u64 = 0x0029;
    const SPI_GETICONMETRICS: u64 = 0x002D;
    const SPI_GETFONTSMOOTHING: u64 = 0x004A;
    const SPI_GETFONTSMOOTHINGTYPE: u64 = 0x200A;
    const SPI_GETFONTSMOOTHINGCONTRAST: u64 = 0x200C;
    const SPI_GETFONTSMOOTHINGORIENTATION: u64 = 0x2012;
    const SPI_GETWHEELSCROLLLINES: u64 = 0x0068;
    const SPI_GETWHEELSCROLLCHARS: u64 = 0x006C;
    match action {
        SPI_GETWHEELSCROLLLINES | SPI_GETWHEELSCROLLCHARS if value_va != 0 => {
            // The Windows default for both.
            write_u32(engine, value_va, 3)?;
            ctx.finish(1)
        }
        SPI_GETFONTSMOOTHING if value_va != 0 => {
            // Refused, Chromium draws every glyph aliased.
            write_u32(engine, value_va, 1)?;
            ctx.finish(1)
        }
        SPI_GETFONTSMOOTHINGTYPE if value_va != 0 => {
            // FE_FONTSMOOTHINGSTANDARD: the host rasterizer has no subpixel
            // coverage, so ClearType would only triple every mask.
            write_u32(engine, value_va, 1)?;
            ctx.finish(1)
        }
        SPI_GETFONTSMOOTHINGCONTRAST if value_va != 0 => {
            write_u32(engine, value_va, 1400)?;
            ctx.finish(1)
        }
        SPI_GETFONTSMOOTHINGORIENTATION if value_va != 0 => {
            // FE_FONTSMOOTHINGORIENTATIONRGB.
            write_u32(engine, value_va, 1)?;
            ctx.finish(1)
        }
        SPI_GETWORKAREA if value_va != 0 => {
            let (left, top, right, bottom) = display.work_area;
            for (offset, value) in [(0, left), (4, top), (8, right), (12, bottom)] {
                super::write_guest_i32(engine, value_va.wrapping_add(offset), value)?;
            }
            ctx.finish(1)
        }
        SPI_GETMOUSE if value_va != 0 => {
            // Three 32-bit mouse params (thresholds + acceleration).
            for i in 0_u64..3 {
                write_u32(engine, value_va.wrapping_add(i.wrapping_mul(4)), 0)?;
            }
            ctx.finish(1)
        }
        SPI_GETNONCLIENTMETRICS if value_va != 0 => {
            let answered = write_non_client_metrics(engine, value_va, param, wide, dpi)?;
            ctx.finish(answered)
        }
        SPI_GETICONTITLELOGFONT if value_va != 0 => {
            let answered = write_icon_title_log_font(engine, value_va, param, wide, dpi)?;
            ctx.finish(answered)
        }
        SPI_GETICONMETRICS if value_va != 0 => {
            // cbSize, the horizontal and vertical spacing, bTitleWrap, lfFont.
            for (offset, value) in [(4, 75), (8, 75), (12, 1)] {
                write_u32(engine, value_va.wrapping_add(offset), value)?;
            }
            let font = value_va.wrapping_add(16);
            let answered = write_icon_title_log_font(engine, font, 0, wide, dpi)?;
            ctx.finish(answered)
        }
        _ if value_va != 0 && system_setting(action).is_some() => {
            write_u32(engine, value_va, system_setting(action).unwrap_or(0))?;
            ctx.finish(1)
        }
        // The structs that lead with their size and describe something that is
        // off: animation, high contrast and the keyboard and sound aids.
        0x0032 | 0x0034 | 0x0036 | 0x003A | 0x003C | 0x0040 | 0x0042 | 0x0048 | 0x0074
            if value_va != 0 =>
        {
            const LARGEST: u32 = 64;
            let size = super::read_u32(engine, value_va)?;
            if !(8..=LARGEST).contains(&size) {
                return ctx.finish(0);
            }
            for offset in (4..u64::from(size)).step_by(4) {
                write_u32(engine, value_va.wrapping_add(offset), 0)?;
            }
            ctx.finish(1)
        }
        _ => ctx.finish(0),
    }
}

/// The settings `SystemParametersInfo` answers with one number: the Windows
/// defaults, but with the animations of menus, lists and tips off.
fn system_setting(action: u64) -> Option<u32> {
    Some(match action {
        0x0001 => 1,       // SPI_GETBEEP
        0x0005 => 1,       // SPI_GETBORDER
        0x000A => 31,      // SPI_GETKEYBOARDSPEED
        0x000E => 0,       // SPI_GETSCREENSAVETIMEOUT
        0x0010 => 0,       // SPI_GETSCREENSAVEACTIVE
        0x0016 => 1,       // SPI_GETKEYBOARDDELAY
        0x0019 => 1,       // SPI_GETICONTITLEWRAP
        0x001B => 0,       // SPI_GETMENUDROPALIGNMENT
        0x0026 => 1,       // SPI_GETDRAGFULLWINDOWS
        0x0044 => 0,       // SPI_GETKEYBOARDPREF
        0x0046 => 0,       // SPI_GETSCREENREADER
        0x0053 => 0,       // SPI_GETLOWPOWERACTIVE
        0x0054 => 0,       // SPI_GETPOWEROFFACTIVE
        0x005E => 0,       // SPI_GETMOUSETRAILS
        0x005F => 0,       // SPI_GETSNAPTODEFBUTTON
        0x0062 => 4,       // SPI_GETMOUSEHOVERWIDTH
        0x0064 => 4,       // SPI_GETMOUSEHOVERHEIGHT
        0x0066 => 400,     // SPI_GETMOUSEHOVERTIME
        0x006A => 400,     // SPI_GETMENUSHOWDELAY
        0x0070 => 10,      // SPI_GETMOUSESPEED
        0x0072 => 0,       // SPI_GETSCREENSAVERRUNNING
        0x1000 => 0,       // SPI_GETACTIVEWINDOWTRACKING
        0x1002 => 0,       // SPI_GETMENUANIMATION
        0x1004 => 0,       // SPI_GETCOMBOBOXANIMATION
        0x1006 => 0,       // SPI_GETLISTBOXSMOOTHSCROLLING
        0x1008 => 1,       // SPI_GETGRADIENTCAPTIONS
        0x100A => 0,       // SPI_GETKEYBOARDCUES
        0x100C => 0,       // SPI_GETACTIVEWNDTRKZORDER
        0x100E => 1,       // SPI_GETHOTTRACKING
        0x1012 => 0,       // SPI_GETMENUFADE
        0x1014 => 0,       // SPI_GETSELECTIONFADE
        0x1016 => 0,       // SPI_GETTOOLTIPANIMATION
        0x1018 => 0,       // SPI_GETTOOLTIPFADE
        0x101A => 0,       // SPI_GETCURSORSHADOW
        0x101C => 0,       // SPI_GETMOUSESONAR
        0x101E => 0,       // SPI_GETMOUSECLICKLOCK
        0x1020 => 0,       // SPI_GETMOUSEVANISH
        0x1022 => 1,       // SPI_GETFLATMENU
        0x1024 => 0,       // SPI_GETDROPSHADOW
        0x103E => 0,       // SPI_GETUIEFFECTS
        0x1040 => 0,       // SPI_GETDISABLEOVERLAPPEDCONTENT
        0x1042 => 1,       // SPI_GETCLIENTAREAANIMATION
        0x1048 => 0,       // SPI_GETCLEARTYPE
        0x2000 => 200_000, // SPI_GETFOREGROUNDLOCKTIMEOUT
        0x2002 => 0,       // SPI_GETACTIVEWNDTRKTIMEOUT
        0x2004 => 7,       // SPI_GETFOREGROUNDFLASHCOUNT
        0x2006 => 1,       // SPI_GETCARETWIDTH
        0x2008 => 1200,    // SPI_GETMOUSECLICKLOCKTIME
        0x200E => 1,       // SPI_GETFOCUSBORDERWIDTH
        0x2010 => 1,       // SPI_GETFOCUSBORDERHEIGHT
        _ => return None,
    })
}

/// Writes the default `NONCLIENTMETRICSA`/`NONCLIENTMETRICSW` for `dpi` and
/// returns the API result (1 written, 0 refused).
///
/// `cbSize` decides how much is written, and the caller may state it in either
/// place Windows accepts: the `ncm.cbSize` field it filled in, or `uiParam`.
/// Vista+ callers pass 344 (A) / 504 (W) and get the whole struct; XP callers
/// pass 340 / 500 and get every field but the trailing `iPaddedBorderWidth`.
/// Writing exactly `cbSize` bytes is what keeps an XP-sized guest buffer intact
/// — the struct built here is the Vista+ one, truncated to the reported size,
/// with `cbSize` echoing it (Windows reports back the size the caller asked
/// for). Any other size is refused, so a caller can never read fields this
/// session did not fill.
fn write_non_client_metrics(
    engine: &mut dyn wie_cpu::CpuEngine,
    value_va: u64,
    param: u64,
    wide: bool,
    dpi: u32,
) -> Result<u64> {
    let (xp_size, vista_size) = if wide {
        (NONCLIENTMETRICS_W_XP_SIZE, NONCLIENTMETRICS_W_SIZE)
    } else {
        (NONCLIENTMETRICS_A_XP_SIZE, NONCLIENTMETRICS_A_SIZE)
    };
    // A zeroed `cbSize` means the caller only filled `uiParam`; a non-zero one
    // is the field the metrics are actually sized by.
    let struct_size = super::read_u32(engine, value_va)?;
    let cb_size = if struct_size != 0 {
        struct_size
    } else {
        u32::try_from(param).unwrap_or(0)
    };
    if cb_size != xp_size && cb_size != vista_size {
        return Ok(0);
    }
    let write_len = usize::try_from(cb_size).context("NONCLIENTMETRICS cbSize must fit usize")?;
    if wide {
        let metrics = NonClientMetricsW::at_dpi(cb_size, dpi);
        super::write_guest_bytes(engine, value_va, &metrics.as_bytes()[..write_len])?;
    } else {
        let metrics = NonClientMetricsA::at_dpi(cb_size, dpi);
        super::write_guest_bytes(engine, value_va, &metrics.as_bytes()[..write_len])?;
    }
    Ok(1)
}

/// Writes the default UI `LOGFONTA`/`LOGFONTW` for `SPI_GETICONTITLELOGFONT`
/// and returns the API result (1 written, 0 refused).
///
/// The query has no `cbSize` field, so `uiParam` is the only statement of buffer
/// size the caller can make; a caller that names one smaller than the struct
/// gets FALSE rather than a 92-byte write into a shorter buffer. `uiParam == 0`
/// means "no size stated" and is accepted, as it is on Windows.
fn write_icon_title_log_font(
    engine: &mut dyn wie_cpu::CpuEngine,
    value_va: u64,
    param: u64,
    wide: bool,
    dpi: u32,
) -> Result<u64> {
    if wide {
        let size = core::mem::size_of::<LogFontW>() as u64;
        if param != 0 && param < size {
            return Ok(0);
        }
        super::write_guest_bytes(engine, value_va, default_ui_log_font_w(dpi).as_bytes())?;
    } else {
        let size = core::mem::size_of::<LogFontA>() as u64;
        if param != 0 && param < size {
            return Ok(0);
        }
        super::write_guest_bytes(engine, value_va, default_ui_log_font_a(dpi).as_bytes())?;
    }
    Ok(1)
}

/// Handles `USER32.dll!SystemParametersInfoA`.
pub fn handle_system_parameters_info_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    handle_system_parameters_info_impl(ctx, false, crate::dpi::dpi())
}
/// Handles `USER32.dll!SystemParametersInfoW`.
pub fn handle_system_parameters_info_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    handle_system_parameters_info_impl(ctx, true, crate::dpi::dpi())
}
/// Handles `USER32.dll!SystemParametersInfoForDpi`.
///
/// The action table is
/// [`handle_system_parameters_info_impl`]'s, in its `W` (Unicode) form —
/// `SystemParametersInfoForDpi` has no ANSI variant.
pub fn handle_system_parameters_info_for_dpi(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    // The fifth argument.
    let dpi = arg(ctx.engine, 4)?;
    let dpi = u32::try_from(dpi & 0xFFFF_FFFF)
        .ok()
        .filter(|&dpi| dpi != 0);
    handle_system_parameters_info_impl(ctx, true, dpi.unwrap_or_else(crate::dpi::dpi))
}
/// Handles `USER32.dll!UnregisterDeviceNotification` — no notifications.
pub fn handle_unregister_device_notification(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let _handle = ctx.engine.read_rcx()?;
    ctx.finish(1)
}
/// Handles `USER32.dll!UnregisterHotKey` — no hotkeys installed.
pub fn handle_unregister_hot_key(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _hwnd = ctx.engine.read_rcx()?;
    let _id = ctx.engine.read_rdx()?;
    ctx.finish(1)
}
/// Handles `USER32.dll!WaitForInputIdle` — the process is immediately idle
/// (WAIT_OBJECT_0).
pub fn handle_wait_for_input_idle(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _process = ctx.engine.read_rcx()?;
    let _timeout = ctx.engine.read_rdx()?;
    ctx.finish(0)
}
/// Handles `USER32.dll!RegisterUserApiHook` — S_OK, no hook installed.
///
/// The hook is the theming API layer `uxtheme.dll` registers on a process that
/// wants visual styles. WIE's window painting is host-side, so there is nothing
/// to install and `uxtheme` falls back to its classic path.
pub fn handle_register_user_api_hook(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _instance = ctx.engine.read_rcx()?;
    let _hook = ctx.engine.read_rdx()?;
    ctx.finish(0)
}

/// Handles `USER32.dll!UnregisterUserApiHook` — S_OK (no hook to remove).
pub fn handle_unregister_user_api_hook(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    ctx.finish(0)
}

/// Handles `USER32.dll!SetSysColors` — TRUE; the system palette stays host-side.
pub fn handle_set_sys_colors(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _count = ctx.engine.read_rcx()?;
    let _elements = ctx.engine.read_rdx()?;
    let _colors = ctx.engine.read_r8()?;
    ctx.finish(1)
}

/// Handles `USER32.dll!GetDpiForSystem` — [`crate::dpi`], matching
/// `GetDpiForWindow`.
pub fn handle_get_dpi_for_system(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(u64::from(crate::dpi::dpi()))
}

/// Handles `USER32.dll!SetThreadDpiAwarenessContext` — no per-thread DPI
/// awareness; returns the previous context, which is NULL because none was ever
/// set.
pub fn handle_set_thread_dpi_awareness_context(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let _context = ctx.engine.read_rcx()?;
    ctx.finish(0)
}

/// Handles `USER32.dll!AreDpiAwarenessContextsEqual` — TRUE when the two
/// arguments name the same context, which is a plain comparison: a
/// `DPI_AWARENESS_CONTEXT` is its own identity, unlike an `HKL`.
pub fn handle_are_dpi_awareness_contexts_equal(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let left = ctx.engine.read_rcx()?;
    let right = ctx.engine.read_rdx()?;
    ctx.finish(u64::from(left == right))
}

/// Handles `USER32.dll!IsValidDpiAwarenessContext` — TRUE only for the one
/// context [`handle_get_thread_dpi_awareness_context`] hands out.
///
/// The valid `DPI_AWARENESS_CONTEXT` values are the five negative sentinels plus
/// a per-monitor-aware handle; WIE reports one of them, so anything else is the
/// documented FALSE rather than a guess.
pub fn handle_is_valid_dpi_awareness_context(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let context = ctx.engine.read_rcx()?;
    let valid = context == crate::win32u::DPI_AWARENESS_CONTEXT_SYSTEM_AWARE;
    ctx.finish(u64::from(valid))
}

/// Handles `USER32.dll!GetThreadDpiAwarenessContext` — the same system-aware
/// context [`crate::win32u::nt_user`] answers for the process.
///
/// One desktop with one DPI is the whole model (see
/// `DPI_AWARENESS_CONTEXT_SYSTEM_AWARE`), and a thread cannot be more aware
/// than its process here, so the two answers agree by construction.
pub fn handle_get_thread_dpi_awareness_context(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    ctx.finish(crate::win32u::DPI_AWARENESS_CONTEXT_SYSTEM_AWARE)
}

/// Handles `USER32.dll!GetAwarenessFromDpiAwarenessContext` —
/// `DPI_AWARENESS_SYSTEM_AWARE` (`2`) for the context above, and
/// `DPI_AWARENESS_INVALID` (`0`) for a null one, as Windows does.
pub fn handle_get_awareness_from_dpi_awareness_context(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    /// `DPI_AWARENESS_SYSTEM_AWARE`.
    const SYSTEM_AWARE: u64 = 2;
    let context = ctx.engine.read_rcx()?;
    ctx.finish(if context == 0 { 0 } else { SYSTEM_AWARE })
}

/// Handles `USER32.dll!GetDpiFromDpiAwarenessContext` — the one DPI
/// [`handle_get_dpi_for_system`] reports.
pub fn handle_get_dpi_from_dpi_awareness_context(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    ctx.finish(u64::from(crate::dpi::dpi()))
}

/// Handles `USER32.dll!GetDpiForMonitorInternal` — S_OK with the one DPI
/// [`handle_get_dpi_for_system`] reports, for whichever monitor is asked.
///
/// This is the behind-`shcore!GetDpiForMonitor` entry point, not a documented
/// `user32` export: `shcore` resolves it by name while loading and stores the
/// pointer in a static, so a missing export leaves that static NULL and the
/// wrapper faults on its first per-monitor DPI query.
pub fn handle_get_dpi_for_monitor_internal(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let _monitor = ctx.engine.read_rcx()?;
    let _dpi_type = ctx.engine.read_rdx()?;
    let dpi_x_va = ctx.engine.read_r8()?;
    let dpi_y_va = ctx.engine.read_r9()?;
    if dpi_x_va != 0 {
        write_u32(ctx.engine, dpi_x_va, crate::dpi::dpi())?;
    }
    if dpi_y_va != 0 {
        write_u32(ctx.engine, dpi_y_va, crate::dpi::dpi())?;
    }
    ctx.finish(0)
}

/// Handles `USER32.dll!GetProcessDpiAwarenessInternal` — S_OK with
/// `PROCESS_SYSTEM_DPI_AWARE`, the awareness
/// [`crate::win32u::DPI_AWARENESS_CONTEXT_SYSTEM_AWARE`] stands for.
///
/// Like [`handle_get_dpi_for_monitor_internal`], `shcore` loads this by name.
pub fn handle_get_process_dpi_awareness_internal(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    /// `PROCESS_SYSTEM_DPI_AWARE`.
    const SYSTEM_DPI_AWARE: u32 = 2;
    let _process = ctx.engine.read_rcx()?;
    let awareness_va = ctx.engine.read_rdx()?;
    if awareness_va != 0 {
        write_u32(ctx.engine, awareness_va, SYSTEM_DPI_AWARE)?;
    }
    ctx.finish(0)
}

/// Screen origin of `hwnd`'s client area: child windows store their position
/// relative to the parent, so the origin is the sum up the parent chain. NULL
/// (the desktop) and unknown handles are the screen origin.
fn window_screen_origin(state: &mut crate::WinApiState, hwnd: u64) -> (i32, i32) {
    let (mut x, mut y) = (0_i32, 0_i32);
    let mut current = hwnd;
    // Bounded walk: a corrupted parent cycle must not hang the host.
    for _ in 0..64 {
        let Some((wx, wy, parent)) =
            super::find_window(state, current).map(|w| (w.x, w.y, w.parent_handle.as_u64()))
        else {
            break;
        };
        x = x.saturating_add(wx);
        y = y.saturating_add(wy);
        if parent == 0 || parent == current {
            break;
        }
        current = parent;
    }
    (x, y)
}

/// Handles `USER32.dll!MapWindowPoints` — translate `cPoints` POINTs (a RECT is
/// two) from `hWndFrom`'s client space to `hWndTo`'s.
///
/// Returns `MAKELONG(dx, dy)` as Windows does; that is 0 when the two origins
/// coincide, which callers must already tolerate on real Windows.
pub fn handle_map_window_points(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let from_window = read_arg(engine, ArgReg::Rcx, "MapWindowPoints")?;
    let to_window = read_arg(engine, ArgReg::Rdx, "MapWindowPoints")?;
    let points_va = read_arg(engine, ArgReg::R8, "MapWindowPoints")?;
    let count =
        u32::try_from(read_arg(engine, ArgReg::R9, "MapWindowPoints")? & 0xFFFF_FFFF).unwrap_or(0);
    let (from_x, from_y) = window_screen_origin(state, from_window);
    let (to_x, to_y) = window_screen_origin(state, to_window);
    let dx = from_x.saturating_sub(to_x);
    let dy = from_y.saturating_sub(to_y);
    if points_va != 0 && (dx != 0 || dy != 0) {
        for index in 0..u64::from(count) {
            let point_va = points_va.saturating_add(index.saturating_mul(8));
            // Read then write: the typed write zero-fills the struct first.
            let (x, y) =
                crate::guest_memory::with_typed_read::<WinPoint, _, _>(engine, point_va, |point| {
                    Ok((point.x, point.y))
                })
                .context("failed to read POINT for MapWindowPoints")?;
            crate::guest_memory::with_typed_write::<WinPoint, _, _>(engine, point_va, |point| {
                point.x = x.saturating_add(dx);
                point.y = y.saturating_add(dy);
                Ok(())
            })
            .context("failed to write POINT for MapWindowPoints")?;
        }
    }
    // MAKELONG(LOWORD(dx), LOWORD(dy)); the truncation to 16 bits is the API.
    let low = u64::from(dx.to_le_bytes()[0]) | (u64::from(dx.to_le_bytes()[1]) << 8);
    let high = u64::from(dy.to_le_bytes()[0]) | (u64::from(dy.to_le_bytes()[1]) << 8);
    ctx.finish(low | (high << 16))
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::{
        ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_HANDLE, ERROR_INVALID_PARAMETER,
        FAKE_DESKTOP_HANDLE, FAKE_WINDOW_STATION_HANDLE, UOI_NAME, UOI_TYPE, handle_close_desktop,
        handle_close_window_station, handle_create_window_station, handle_get_class_info_ex_w,
        handle_get_class_info_w, handle_get_process_window_station, handle_get_thread_desktop,
        handle_get_user_object_information_w, handle_msg_wait_for_multiple_objects,
        handle_msg_wait_for_multiple_objects_ex, handle_set_thread_desktop,
    };
    use crate::test_support::{test_engine, test_environment, test_state_with_bump_heap};
    use crate::{HandlerContext, WinApiState};
    use wie_cpu::CpuEngine;

    /// 0x100_0000 + 0x1_0000 - 0x100 (leave room for a dummy return address).
    const STACK_TOP: u64 = 0x100_FF00;
    /// Where the one-element handle array lives, inside the mapped test pages.
    const HANDLES_BUF: u64 = 0x3000;

    /// `WAIT_OBJECT_0` and `WAIT_TIMEOUT` as the guest receives them.
    const WAIT_OBJECT_0: u64 = 0;
    const WAIT_TIMEOUT: u64 = 258;

    /// Run `MsgWaitForMultipleObjectsEx(1, &event, dwMilliseconds, dwWakeMask,
    /// dwFlags)` and return its answer.
    fn wait_on_event(state: &mut WinApiState, event: u64, timeout_ms: u64) -> u64 {
        let mut engine = test_engine();
        engine
            .mem_write(HANDLES_BUF, &event.to_le_bytes())
            .expect("write handle array");
        engine.write_rcx(1).expect("nCount");
        engine.write_rdx(HANDLES_BUF).expect("pHandles");
        engine.write_r8(timeout_ms).expect("dwMilliseconds");
        engine.write_r9(0).expect("dwWakeMask");
        engine.write_rsp(STACK_TOP).expect("rsp");
        engine
            .mem_write(STACK_TOP + 0x28, &0_u64.to_le_bytes())
            .expect("dwFlags");
        handle_msg_wait_for_multiple_objects_ex(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            state,
        ))
        .expect("MsgWaitForMultipleObjectsEx handler should succeed")
        .return_value
    }

    /// Read a NUL-terminated UTF-16 string out of the guest.
    fn read_wide(engine: &mut wie_cpu::IcedCpu, va: u64) -> String {
        let mut units = Vec::new();
        loop {
            let mut word = [0_u8; 2];
            engine
                .mem_read(va + units.len() as u64 * 2, &mut word)
                .expect("read wide");
            let unit = u16::from_le_bytes(word);
            if unit == 0 {
                break;
            }
            units.push(unit);
        }
        String::from_utf16_lossy(&units)
    }

    /// The window-station probe answers with `WinSta0`'s identity: the station
    /// name, its object type, and `WSF_VISIBLE` in its flags.
    #[test]
    fn user_object_information_names_the_interactive_station() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();

        const INFO: u64 = 0x3000;
        const NEEDED: u64 = 0x3100;
        let run = |engine: &mut wie_cpu::IcedCpu, state: &mut WinApiState, index: u64, len: u64| {
            engine.write_rcx(FAKE_WINDOW_STATION_HANDLE).ok();
            engine.write_rdx(index).ok();
            engine.write_r8(INFO).ok();
            engine.write_r9(len).ok();
            engine.write_rsp(STACK_TOP).ok();
            engine
                .mem_write(STACK_TOP + 0x28, &NEEDED.to_le_bytes())
                .expect("lpnLengthNeeded");
            handle_get_user_object_information_w(&mut HandlerContext::new(
                engine,
                test_environment(),
                state,
            ))
            .expect("GetUserObjectInformationW")
            .return_value
        };

        assert_eq!(run(&mut engine, &mut state, UOI_NAME, 64), 1);
        assert_eq!(read_wide(&mut engine, INFO), "WinSta0");
        assert_eq!(run(&mut engine, &mut state, UOI_TYPE, 64), 1);
        assert_eq!(read_wide(&mut engine, INFO), "WindowStation");

        // A short buffer reports the size it needs and fails.
        let mut needed = [0_u8; 4];
        engine.mem_read(NEEDED, &mut needed).expect("read needed");
        assert_eq!(
            u32::from_le_bytes(needed),
            28,
            "\"WindowStation\" is 13 UTF-16 units plus the NUL, in bytes"
        );
        assert_eq!(run(&mut engine, &mut state, UOI_NAME, 4), 0);
        assert_eq!(
            state.process.last_error, ERROR_INSUFFICIENT_BUFFER,
            "a short buffer is ERROR_INSUFFICIENT_BUFFER"
        );
    }

    /// Creating a station or desktop aliases WIE's single pair, and closing
    /// one does not take the window system away: the handle keeps answering.
    ///
    /// The sandbox creates an alternate desktop to isolate itself; a refused
    /// handle sends it down its "no desktop" path, and a torn-down one leaves
    /// the guest with no station at all — neither is a state WIE represents.
    #[test]
    fn window_station_lifecycle_keeps_the_single_station() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();

        let call =
            |engine: &mut wie_cpu::IcedCpu,
             state: &mut WinApiState,
             f: fn(&mut HandlerContext<'_>) -> anyhow::Result<crate::WinApiHandlerResult>,
             arg: u64| {
                engine.write_rcx(arg).ok();
                engine.write_rsp(STACK_TOP).ok();
                f(&mut HandlerContext::new(engine, test_environment(), state))
                    .expect("handler")
                    .return_value
            };

        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_get_process_window_station,
                0
            ),
            FAKE_WINDOW_STATION_HANDLE
        );
        assert_eq!(
            call(&mut engine, &mut state, handle_create_window_station, 0),
            FAKE_WINDOW_STATION_HANDLE,
            "a created station is the one station"
        );
        assert_eq!(
            call(&mut engine, &mut state, handle_get_thread_desktop, 0),
            FAKE_DESKTOP_HANDLE
        );
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_close_window_station,
                FAKE_WINDOW_STATION_HANDLE
            ),
            1,
            "closing succeeds"
        );
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_close_desktop,
                FAKE_DESKTOP_HANDLE
            ),
            1
        );
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_set_thread_desktop,
                FAKE_DESKTOP_HANDLE
            ),
            1
        );
    }

    #[test]
    fn msg_wait_for_multiple_objects_ex_returns_a_signaled_event() {
        let mut state = test_state_with_bump_heap();
        let (event, _object) = state.kernel.sync.register_event(true, true);
        assert_eq!(
            wait_on_event(&mut state, event, 0),
            WAIT_OBJECT_0,
            "a signaled event wins over the zero timeout"
        );
    }

    #[test]
    fn msg_wait_for_multiple_objects_ex_times_out_on_an_unsignaled_event() {
        let mut state = test_state_with_bump_heap();
        let (event, _object) = state.kernel.sync.register_event(true, false);
        assert_eq!(
            wait_on_event(&mut state, event, 0),
            WAIT_TIMEOUT,
            "a zero timeout on an unsignaled event is WAIT_TIMEOUT"
        );
    }

    /// Run one of the two MsgWait handlers with full register control; the
    /// caller owns the engine (so pre-written handle memory survives) and
    /// passes it in.
    #[allow(clippy::too_many_arguments)]
    fn msg_wait_call(
        state: &mut WinApiState,
        engine: &mut wie_cpu::IcedCpu,
        handler: MsgWaitHandler,
        count: u64,
        handles_va: u64,
        arg3: u64,
        arg4: u64,
        stack_arg: u64,
    ) -> anyhow::Result<u64> {
        engine.write_rcx(count).expect("nCount");
        engine.write_rdx(handles_va).expect("pHandles");
        engine.write_r8(arg3).expect("arg 3");
        engine.write_r9(arg4).expect("arg 4");
        engine.write_rsp(STACK_TOP).expect("rsp");
        engine
            .mem_write(STACK_TOP + 0x28, &stack_arg.to_le_bytes())
            .expect("5th argument");
        Ok(handler(&mut HandlerContext::new(engine, test_environment(), state))?.return_value)
    }

    /// Which MsgWait handler to drive (the two argument layouts).
    type MsgWaitHandler = fn(&mut HandlerContext<'_>) -> anyhow::Result<crate::WinApiHandlerResult>;

    /// `nCount == 0` with a zero timeout on an empty queue is a legitimate
    /// `WAIT_TIMEOUT` — the regression that made Qt busy-poll was answering
    /// `WAIT_FAILED` here.
    #[test]
    fn msg_wait_with_no_handles_and_zero_timeout_is_wait_timeout() {
        let mut state = test_state_with_bump_heap();
        let mut engine = test_engine();
        let ex = msg_wait_call(
            &mut state,
            &mut engine,
            handle_msg_wait_for_multiple_objects_ex,
            0,
            0,
            0,      // dwMilliseconds
            0x1cff, // QS_ALLINPUT
            0x6,    // MWMO_ALERTABLE | MWMO_INPUTAVAILABLE
        )
        .expect("MsgWaitForMultipleObjectsEx");
        assert_eq!(ex, WAIT_TIMEOUT, "nCount=0 + timeout 0 is WAIT_TIMEOUT");
        assert_eq!(state.process.last_error, 0);
    }

    /// A message already queued for the calling thread answers
    /// `WAIT_OBJECT_0 + nCount` — for `nCount == 0`, plain `WAIT_OBJECT_0`.
    #[test]
    fn msg_wait_returns_message_ready_for_a_posted_thread_message() {
        let mut state = test_state_with_bump_heap();
        state
            .post_message(crate::handles::Hwnd::NULL, 0x0400, 0, 0)
            .expect("post a thread message");
        let mut engine = test_engine();
        let ex = msg_wait_call(
            &mut state,
            &mut engine,
            handle_msg_wait_for_multiple_objects_ex,
            0,
            0,
            0,
            0x1cff,
            0,
        )
        .expect("MsgWaitForMultipleObjectsEx");
        assert_eq!(ex, WAIT_OBJECT_0, "a queued message is WAIT_OBJECT_0 + 0");
    }

    /// Nothing ready and `INFINITE` left to wait: the handler parks through
    /// the runtime, stashing the full request keyed by the calling TID.
    #[test]
    fn msg_wait_with_nothing_ready_and_infinite_timeout_parks() {
        let mut state = test_state_with_bump_heap();
        let mut engine = test_engine();
        let park_err = msg_wait_call(
            &mut state,
            &mut engine,
            handle_msg_wait_for_multiple_objects_ex,
            0,
            0,
            u64::from(u32::MAX), // dwMilliseconds = INFINITE
            0x1cff,
            0,
        )
        .expect_err("an infinite empty wait must park");
        let Some(crate::WinApiControlSignal::HostPark {
            reason: crate::HostParkReason::MsgWaitMultiple,
        }) = park_err.downcast_ref()
        else {
            panic!("expected HostParkReason::MsgWaitMultiple, got {park_err:?}");
        };
        let tid = state.kernel.threads.current_tid();
        let request = state
            .kernel
            .sync
            .msg_wait
            .get(&tid)
            .expect("the request is stashed for the waiter");
        assert!(request.handles.is_empty());
        assert_eq!(request.timeout_ms, u32::MAX);
        assert_eq!(request.wake_mask, 0x1cff);
    }

    /// A message queued for ANOTHER thread does not qualify: queues are
    /// per-thread, and waking on someone else's message would turn the wait
    /// into a poll.
    #[test]
    fn msg_wait_ignores_messages_addressed_to_another_thread() {
        let mut state = test_state_with_bump_heap();
        const OTHER_TID: u32 = 0x4242;
        state
            .lock_message_queue()
            .push_to(OTHER_TID, crate::handles::Hwnd::NULL, 0x0400, 0, 0)
            .expect("post to another thread's queue");
        let mut engine = test_engine();
        let park_err = msg_wait_call(
            &mut state,
            &mut engine,
            handle_msg_wait_for_multiple_objects_ex,
            0,
            0,
            u64::from(u32::MAX),
            0x1cff,
            0,
        )
        .expect_err("another thread's message must not wake this wait");
        assert!(matches!(
            park_err.downcast_ref::<crate::WinApiControlSignal>(),
            Some(crate::WinApiControlSignal::HostPark {
                reason: crate::HostParkReason::MsgWaitMultiple,
            })
        ));
    }

    /// Wait-any reports the SIGNALED handle's index, not the first slot.
    #[test]
    fn msg_wait_reports_the_signaled_handles_index() {
        let mut state = test_state_with_bump_heap();
        let (first, _object) = state.kernel.sync.register_event(true, false);
        let (second, _object) = state.kernel.sync.register_event(true, true);
        let mut engine = test_engine();
        engine
            .mem_write(HANDLES_BUF, &first.to_le_bytes())
            .expect("write handle 0");
        engine
            .mem_write(HANDLES_BUF + 8, &second.to_le_bytes())
            .expect("write handle 1");
        let ex = msg_wait_call(
            &mut state,
            &mut engine,
            handle_msg_wait_for_multiple_objects_ex,
            2,
            HANDLES_BUF,
            0,
            0,
            0,
        )
        .expect("MsgWaitForMultipleObjectsEx");
        assert_eq!(ex, WAIT_OBJECT_0 + 1, "WAIT_OBJECT_0 + index of the signal");
    }

    /// `MWMO_WAITALL` arrives in the STACK argument and flips the wait to
    /// wait-all: with one signaled and one unsignaled event, wait-any answers
    /// `WAIT_OBJECT_0` while `MWMO_WAITALL` answers `WAIT_TIMEOUT`.
    #[test]
    fn ex_variant_reads_mwmo_waitall_from_the_stack_argument() {
        let mut state = test_state_with_bump_heap();
        let (signaled, _object) = state.kernel.sync.register_event(true, true);
        let (unsignaled, _object) = state.kernel.sync.register_event(true, false);
        let mut engine = test_engine();
        engine
            .mem_write(HANDLES_BUF, &signaled.to_le_bytes())
            .expect("write handle 0");
        engine
            .mem_write(HANDLES_BUF + 8, &unsignaled.to_le_bytes())
            .expect("write handle 1");
        let wait_any = msg_wait_call(
            &mut state,
            &mut engine,
            handle_msg_wait_for_multiple_objects_ex,
            2,
            HANDLES_BUF,
            0, // dwMilliseconds
            0,
            0, // no MWMO_WAITALL
        )
        .expect("wait-any");
        assert_eq!(wait_any, WAIT_OBJECT_0);
        let wait_all = msg_wait_call(
            &mut state,
            &mut engine,
            handle_msg_wait_for_multiple_objects_ex,
            2,
            HANDLES_BUF,
            0,
            0,
            0x1, // MWMO_WAITALL
        )
        .expect("MWMO_WAITALL");
        assert_eq!(wait_all, WAIT_TIMEOUT, "one unsignaled handle blocks all");
    }

    /// Non-Ex layout: `fWaitAll` comes from R8 and `dwMilliseconds` from R9,
    /// with the wake mask on the stack — the reverse of the Ex variant.
    #[test]
    fn non_ex_variant_reads_fwait_all_and_timeout_from_their_own_slots() {
        let mut state = test_state_with_bump_heap();
        let (signaled, _object) = state.kernel.sync.register_event(true, true);
        let (unsignaled, _object) = state.kernel.sync.register_event(true, false);
        let mut engine = test_engine();
        engine
            .mem_write(HANDLES_BUF, &signaled.to_le_bytes())
            .expect("write handle 0");
        engine
            .mem_write(HANDLES_BUF + 8, &unsignaled.to_le_bytes())
            .expect("write handle 1");
        let stack_mask = 0x1cff;
        // R8 = fWaitAll = 0, R9 = dwMilliseconds = 0: wait-any succeeds.
        let wait_any = msg_wait_call(
            &mut state,
            &mut engine,
            handle_msg_wait_for_multiple_objects,
            2,
            HANDLES_BUF,
            0,
            0,
            stack_mask,
        )
        .expect("non-Ex wait-any");
        assert_eq!(wait_any, WAIT_OBJECT_0);
        // R8 = fWaitAll = 1: the unsignaled second handle blocks.
        let wait_all = msg_wait_call(
            &mut state,
            &mut engine,
            handle_msg_wait_for_multiple_objects,
            2,
            HANDLES_BUF,
            1,
            0,
            stack_mask,
        )
        .expect("non-Ex wait-all");
        assert_eq!(wait_all, WAIT_TIMEOUT);
        // The stack slot is the wake MASK, not a timeout: a nonzero value
        // there with a zero R9 timeout still answers WAIT_TIMEOUT, not an
        // infinite park.
        let masked = msg_wait_call(
            &mut state,
            &mut engine,
            handle_msg_wait_for_multiple_objects,
            0,
            0,
            0,
            0,
            stack_mask,
        )
        .expect("non-Ex empty wait");
        assert_eq!(masked, WAIT_TIMEOUT);
    }

    /// More than `MAXIMUM_WAIT_OBJECTS - 1` handles is `WAIT_FAILED` +
    /// `ERROR_INVALID_PARAMETER` (one index is reserved for the
    /// message-ready result).
    #[test]
    fn msg_wait_rejects_more_than_63_handles() {
        let mut state = test_state_with_bump_heap();
        let mut engine = test_engine();
        let ex = msg_wait_call(
            &mut state,
            &mut engine,
            handle_msg_wait_for_multiple_objects_ex,
            64,
            HANDLES_BUF,
            0,
            0,
            0,
        )
        .expect("MsgWaitForMultipleObjectsEx");
        assert_eq!(ex, u64::from(crate::WAIT_FAILED));
        assert_eq!(state.process.last_error, ERROR_INVALID_PARAMETER);
    }

    /// An unknown handle is `WAIT_FAILED` + `ERROR_INVALID_HANDLE`.
    #[test]
    fn msg_wait_rejects_an_unknown_handle() {
        let mut state = test_state_with_bump_heap();
        let mut engine = test_engine();
        let ex = msg_wait_call(
            &mut state,
            &mut engine,
            handle_msg_wait_for_multiple_objects_ex,
            1,
            HANDLES_BUF, // never written: reads back 0 (not a live handle)
            0,
            0,
            0,
        )
        .expect("MsgWaitForMultipleObjectsEx");
        assert_eq!(ex, u64::from(crate::WAIT_FAILED));
        assert_eq!(state.process.last_error, ERROR_INVALID_HANDLE);
    }

    /// Read a `u32` out of the guest at `va`.
    fn read_dword(engine: &mut wie_cpu::IcedCpu, va: u64) -> u32 {
        let mut bytes = [0_u8; 4];
        engine.mem_read(va, &mut bytes).expect("read dword");
        u32::from_le_bytes(bytes)
    }

    /// Read a `u64` out of the guest at `va`.
    fn read_qword(engine: &mut wie_cpu::IcedCpu, va: u64) -> u64 {
        let mut bytes = [0_u8; 8];
        engine.mem_read(va, &mut bytes).expect("read qword");
        u64::from_le_bytes(bytes)
    }

    /// A registered Unicode class with a known procedure, as
    /// `RegisterClassExW` leaves one behind.
    fn register_wide_class(state: &mut WinApiState) -> u64 {
        const WINDOW_PROC: u64 = 0x7000_1000;
        let atom = crate::user32::register_window_class(
            state,
            crate::WindowClassRecord {
                atom: 0,
                class_name: "ChromiumWindow".to_owned(),
                window_proc: WINDOW_PROC,
                style: 0x0020_0000,
                instance_handle: 0x4000_0000,
                icon_handle: 0,
                cursor_handle: 0,
                background_brush: 0,
                small_icon_handle: 0,
                menu_name: 0,
                unicode: true,
            },
        )
        .expect("register class");
        assert_ne!(atom, 0, "register_window_class must assign an atom");
        atom
    }

    /// `GetClassInfoExW(hinst, MAKEINTATOM(atom), &wc)` — Chromium's window
    /// bootstrap path. The atom names the class, the return value is that atom
    /// (so `MAKEINTATOM` comparisons hold), and `cbSize` must be
    /// `sizeof(WNDCLASSEXW)` for the guest's own size check to accept the fill.
    #[test]
    fn get_class_info_ex_w_by_atom_fills_a_full_wndclassexw() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        let atom = register_wide_class(&mut state);

        const WNDCLASSEX_BUF: u64 = 0x3000;
        const WNDCLASS_BUF: u64 = 0x3100;

        engine.write_rcx(0x4000_0000).ok();
        engine.write_rdx(atom).ok();
        engine.write_r8(WNDCLASSEX_BUF).ok();
        let result = handle_get_class_info_ex_w(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("GetClassInfoExW handler")
        .return_value;
        assert_eq!(result, atom, "GetClassInfoExW returns the class atom");
        assert_eq!(
            read_dword(&mut engine, WNDCLASSEX_BUF),
            80,
            "cbSize is sizeof(WNDCLASSEXW) on Win64"
        );
        assert_eq!(
            read_qword(&mut engine, WNDCLASSEX_BUF + 8),
            0x7000_1000,
            "lpfnWndProc @0x08 carries the registered procedure"
        );

        // The older entry point answers the same record and the same atom.
        engine.write_rcx(0x4000_0000).ok();
        engine.write_rdx(atom).ok();
        engine.write_r8(WNDCLASS_BUF).ok();
        let result = handle_get_class_info_w(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("GetClassInfoW handler")
        .return_value;
        assert_eq!(result, atom, "GetClassInfoW returns the class atom");
        assert_eq!(
            read_qword(&mut engine, WNDCLASS_BUF + 8),
            0x7000_1000,
            "WNDCLASSW lpfnWndProc @0x08"
        );

        // An atom no class was registered under resolves nothing.
        engine.write_rcx(0x4000_0000).ok();
        engine.write_rdx(0xFFF0).ok();
        engine.write_r8(WNDCLASSEX_BUF).ok();
        assert_eq!(
            handle_get_class_info_ex_w(&mut HandlerContext::new(
                &mut engine,
                test_environment(),
                &mut state,
            ))
            .expect("GetClassInfoExW handler")
            .return_value,
            0,
            "an unregistered atom resolves no class"
        );
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod display_settings_tests {
    use super::*;
    use crate::guest_memory::read_u32;
    use crate::state::DisplayMetrics;
    use crate::test_support::{test_engine, test_environment, test_state_with_bump_heap};
    use crate::{WinApiHandlerResult, WinApiState};
    use wie_cpu::{CpuEngine, IcedCpu};

    /// A guest scratch page for the DEVMODEW the display handlers write.
    const MODE: u64 = 0x8000;
    const STACK_TOP: u64 = 0x100_FF00;

    /// `DEVMODEW` offsets the display handlers fill (`wingdi.h`, x64).
    const DM_SIZE: u64 = 0x44;
    const DM_PELSWIDTH: u64 = 0xAC;
    const DM_PELSHEIGHT: u64 = 0xB0;
    const DM_DISPLAYFREQUENCY: u64 = 0xB8;

    fn call(
        engine: &mut IcedCpu,
        state: &mut WinApiState,
        handler: fn(&mut HandlerContext<'_>) -> Result<WinApiHandlerResult>,
        args: &[u64],
    ) -> u64 {
        engine
            .write_rcx(args.first().copied().unwrap_or(0))
            .expect("rcx");
        engine
            .write_rdx(args.get(1).copied().unwrap_or(0))
            .expect("rdx");
        engine
            .write_r8(args.get(2).copied().unwrap_or(0))
            .expect("r8");
        engine
            .write_r9(args.get(3).copied().unwrap_or(0))
            .expect("r9");
        engine.write_rsp(STACK_TOP).expect("rsp");
        handler(&mut HandlerContext::new(engine, test_environment(), state))
            .expect("handler should succeed")
            .return_value
    }

    #[test]
    fn destroy_cursor_accepts_every_shared_cursor_handle() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();

        assert_eq!(
            call(
                &mut engine,
                &mut state,
                crate::user32::icons::handle_destroy_icon,
                &[crate::user32::FAKE_CURSOR_HANDLE]
            ),
            1,
            "the shared cursor is left alone and the call succeeds"
        );
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                crate::user32::icons::handle_destroy_icon,
                &[0]
            ),
            0,
            "a NULL cursor fails"
        );
    }

    #[test]
    fn enum_display_settings_ex_w_reports_the_session_mode() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        state.display = DisplayMetrics::new(1024, 768);

        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_enum_display_settings_ex_w,
                &[0, 0, MODE, 0]
            ),
            1
        );
        assert_eq!(read_u32(&mut engine, MODE + DM_SIZE).expect("dmSize"), 220);
        assert_eq!(
            read_u32(&mut engine, MODE + DM_PELSWIDTH).expect("dmPelsWidth"),
            1024
        );
        assert_eq!(
            read_u32(&mut engine, MODE + DM_PELSHEIGHT).expect("dmPelsHeight"),
            768
        );
        assert_eq!(
            read_u32(&mut engine, MODE + DM_DISPLAYFREQUENCY).expect("dmDisplayFrequency"),
            60
        );

        // ENUM_CURRENT_SETTINGS (-1) is the same mode; EDS_RAWMODE (0x2) and
        // EDS_ROTATEDMODE (0x4) change nothing for a display with one mode.
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_enum_display_settings_ex_w,
                &[0, 0xFFFF_FFFF, MODE, 0x2 | 0x4]
            ),
            1
        );
        assert_eq!(
            read_u32(&mut engine, MODE + DM_PELSWIDTH).expect("dmPelsWidth"),
            1024
        );
        // A second mode is past the end of the enumeration, and so is a NULL
        // output buffer.
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_enum_display_settings_ex_w,
                &[0, 1, MODE, 0]
            ),
            0
        );
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_enum_display_settings_ex_w,
                &[0, 0, 0, 0]
            ),
            0
        );
    }

    #[test]
    fn enum_display_settings_ex_w_agrees_with_the_plain_spelling() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();

        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_enum_display_settings_w,
                &[0, 0, MODE]
            ),
            1
        );
        let mut plain = [0_u8; 220];
        engine
            .mem_read(MODE, &mut plain)
            .expect("read the DEVMODEW EnumDisplaySettingsW wrote");
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_enum_display_settings_ex_w,
                &[0, 0, MODE, 0]
            ),
            1
        );
        let mut with_flags = [0_u8; 220];
        engine
            .mem_read(MODE, &mut with_flags)
            .expect("read the DEVMODEW EnumDisplaySettingsExW wrote");
        assert_eq!(plain, with_flags, "one mode, one DEVMODEW, either spelling");
    }
}

/// `HWINSTA` for WIE's single window station.
///
/// WIE models one interactive station (`WinSta0`) with one desktop
/// (`Default`), so the handles are constants: nothing can close or replace
/// them, and a guest that compares them only ever sees "the same one".
const FAKE_WINDOW_STATION_HANDLE: u64 = 0x0000_0000_6900_0001;
/// `HDESK` for that station's default desktop.
const FAKE_DESKTOP_HANDLE: u64 = 0x0000_0000_6900_0002;
/// `UOI_FLAGS` — `USEROBJECTFLAGS`, the only index with a binary payload.
const UOI_FLAGS: u64 = 1;
/// `UOI_NAME` — the object's name, as a NUL-terminated UTF-16 string.
const UOI_NAME: u64 = 2;
/// `UOI_TYPE` — `WindowStation` or `Desktop`.
const UOI_TYPE: u64 = 6;
/// `WSF_VISIBLE` — the station is visible on the interactive desktop.
const WSF_VISIBLE: u32 = 0x0001;
/// `ERROR_INSUFFICIENT_BUFFER`.
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;

/// Handles `USER32.dll!GetProcessWindowStation` — the process's station.
pub fn handle_get_process_window_station(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    ctx.finish(FAKE_WINDOW_STATION_HANDLE)
}

/// Handles `USER32.dll!GetThreadDesktop` — the station's `Default` desktop.
///
/// The thread id is accepted and ignored: there is one desktop, so every
/// thread's answer is the same handle.
pub fn handle_get_thread_desktop(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _thread_id = ctx.engine.read_rcx()?;
    ctx.finish(FAKE_DESKTOP_HANDLE)
}

/// `HWINSTA CreateWindowStationW/A(name, flags, access, sa)`
///
/// WIE models one station, so a create aliases it: the guest gets the same
/// handle back and its own name is not recorded. Desktop isolation has no
/// meaning here — every guest window already shares one surface — and refusing
/// the call would send the sandbox down its "no alternate desktop" path for a
/// restriction this emulator does not enforce.
pub fn handle_create_window_station(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(FAKE_WINDOW_STATION_HANDLE)
}

/// `HDESK CreateDesktopW/A(name, device, flags, access, sa)` — the same alias
/// as [`handle_create_window_station`], for the one `Default` desktop.
pub fn handle_create_desktop(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(FAKE_DESKTOP_HANDLE)
}

/// `BOOL SetProcessWindowStation(HWINSTA)` — there is only one to select.
pub fn handle_set_process_window_station(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let _station = ctx.engine.read_rcx()?;
    ctx.finish(1)
}

/// `BOOL SetThreadDesktop(HDESK)` — every thread already runs on `Default`.
pub fn handle_set_thread_desktop(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _desktop = ctx.engine.read_rcx()?;
    ctx.finish(1)
}

/// `BOOL CloseWindowStation(HWINSTA)` — succeeds, and the constant handle keeps
/// working: closing the only station would leave the guest with no window
/// system at all, which is not a state this emulator can represent.
pub fn handle_close_window_station(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _station = ctx.engine.read_rcx()?;
    ctx.finish(1)
}

/// `BOOL CloseDesktop(HDESK)` — the desktop counterpart of
/// [`handle_close_window_station`].
pub fn handle_close_desktop(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _desktop = ctx.engine.read_rcx()?;
    ctx.finish(1)
}

/// `BOOL SetUserObjectInformationA/W(HANDLE hObj, int nIndex, PVOID pvInfo,
/// DWORD nLength)`: the flags of the process's one desktop and window station.
///
/// shortcut: accepted and not kept; what programs set here only concerns other
/// desktops' hooks and exceptions in timer callbacks, which WIE does not have.
pub fn handle_set_user_object_information(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    ctx.finish(1)
}

/// `BOOL GetUserObjectInformationW(HANDLE hObj, int nIndex, PVOID pvInfo,
/// DWORD nLength, LPDWORD lpnLengthNeeded)`
///
/// Answers the three indices a window-station probe asks for — `UOI_NAME`,
/// `UOI_TYPE` and `UOI_FLAGS` — for the station and desktop handles above.
/// Anything else is `ERROR_INVALID_PARAMETER`: WIE has no user SID or heap
/// size to report, and inventing one would be worse than saying so.
pub fn handle_get_user_object_information_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let object = engine.read_rcx()?;
    let index = engine.read_rdx()?;
    let info_va = engine.read_r8()?;
    let length = engine.read_r9()? & 0xffff_ffff;
    let needed_va = crate::win64_args::arg(engine, 4)
        .context("failed to read GetUserObjectInformationW length needed")?;
    let is_station = object == FAKE_WINDOW_STATION_HANDLE;

    let payload: Vec<u8> = match (index, is_station) {
        (UOI_NAME, true) => wide_z("WinSta0"),
        (UOI_NAME, false) => wide_z("Default"),
        (UOI_TYPE, true) => wide_z("WindowStation"),
        (UOI_TYPE, false) => wide_z("Desktop"),
        (UOI_FLAGS, true) => {
            let mut flags = vec![0_u8; 12];
            // fInherit = FALSE, fReserved = FALSE, dwFlags = WSF_VISIBLE.
            flags[8..12].copy_from_slice(&WSF_VISIBLE.to_le_bytes());
            flags
        }
        (UOI_FLAGS, false) => vec![0_u8; 12],
        _ => {
            ctx.state.process.last_error = ERROR_INVALID_PARAMETER;
            return ctx.finish(0);
        }
    };
    let needed = u64::try_from(payload.len()).unwrap_or(0);
    if needed_va != 0 {
        write_u32(engine, needed_va, u32::try_from(needed).unwrap_or(u32::MAX))?;
    }
    if info_va == 0 || length < needed {
        ctx.state.process.last_error = ERROR_INSUFFICIENT_BUFFER;
        return ctx.finish(0);
    }
    engine
        .mem_write(info_va, &payload)
        .context("failed to write GetUserObjectInformationW payload")?;
    ctx.state.process.last_error = 0;
    ctx.finish(1)
}

/// A NUL-terminated UTF-16 encoding of `text`, the shape every
/// `GetUserObjectInformationW` string index uses.
fn wide_z(text: &str) -> Vec<u8> {
    let mut bytes = Vec::new();
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes.extend_from_slice(&0_u16.to_le_bytes());
    bytes
}

/// `DEVICE_NOTIFY_WINDOW_HANDLE` (winuser.h): `hRecipient` is a window that
/// receives `WM_POWERBROADCAST`.
const DEVICE_NOTIFY_WINDOW_HANDLE: u64 = 0;
/// `DEVICE_NOTIFY_CALLBACK`: `hRecipient` is a
/// `DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS` whose callback is invoked instead.
const DEVICE_NOTIFY_CALLBACK: u64 = 2;

/// Handles `USER32.dll!RegisterSuspendResumeNotification` — a standing
/// registration that never fires.
///
/// Chromium's power monitor resolves this by name, requires a non-NULL answer
/// (`base/power_monitor/power_monitor_device_source_win.cc` treats NULL as "no
/// power notifications exist on this Windows", and the caller drops the whole
/// power-manager path), then polls the window or the callback for suspend and
/// resume events. WIE never suspends the guest, so the registration is real but
/// permanently idle: the handle keeps the caller's normal path alive and no
/// notification is ever delivered.
pub fn handle_register_suspend_resume_notification(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let recipient = read_arg(engine, ArgReg::Rcx, "RegisterSuspendResumeNotification")?;
    let flags = read_arg(engine, ArgReg::Rdx, "RegisterSuspendResumeNotification")?;
    // A NULL recipient, or a delivery mode that is neither of the two the API
    // documents, is the documented failure.
    if recipient == 0 || (flags != DEVICE_NOTIFY_WINDOW_HANDLE && flags != DEVICE_NOTIFY_CALLBACK) {
        return ctx.finish(0);
    }
    ctx.finish(super::FAKE_POWER_NOTIFY_HANDLE)
}

/// Handles `USER32.dll!UnregisterSuspendResumeNotification` — TRUE for the
/// handle [`handle_register_suspend_resume_notification`] issued, and for a
/// NULL one, which Windows ignores.
pub fn handle_unregister_suspend_resume_notification(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let handle = ctx.engine.read_rcx()?;
    let known = handle == 0 || handle == super::FAKE_POWER_NOTIFY_HANDLE;
    ctx.finish(u64::from(known))
}

/// Handles `USER32.dll!SetProcessDpiAwarenessInternal`.
///
/// The pre-`DPI_AWARENESS_CONTEXT` spelling of process DPI awareness, which
/// Wine's `shcore.dll` delay-loads to serve `SetProcessDpiAwareness`. WIE
/// reports one fixed 96-dpi desktop (`GetDpiForSystem` = `GetDpiForWindow` =
/// 96), so every level this API can set behaves identically here: the process
/// is what [`super::handle_get_dpi_for_system`] describes, whatever the guest
/// asks for. `DPI_AWARENESS_INVALID` is the documented refusal.
pub fn handle_set_process_dpi_awareness_internal(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    /// `DPI_AWARENESS` (shellscalingapi.h): UNAWARE, SYSTEM_AWARE,
    /// PER_MONITOR_AWARE. `DPI_AWARENESS_INVALID` is `-1`, so it arrives as
    /// `0xffff_ffff` from a 32-bit argument.
    const DPI_AWARENESS_PER_MONITOR_AWARE: u64 = 2;

    let engine = &mut *ctx.engine;
    let awareness = read_arg(engine, ArgReg::Rcx, "SetProcessDpiAwarenessInternal")? & 0xffff_ffff;
    if awareness > DPI_AWARENESS_PER_MONITOR_AWARE {
        ctx.state.process.last_error = ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    }
    ctx.finish(1)
}

/// Handles `USER32.dll!SetProcessDpiAwarenessContext`.
///
/// The `DPI_AWARENESS_CONTEXT` spelling, which Chromium tries first and falls
/// back from when it fails. WIE's desktop is one fixed 96-dpi surface, so every
/// documented context is already true of the process; the call records nothing
/// and succeeds, exactly as [`handle_set_process_dpi_awareness_internal`] does
/// for the older spelling. `GetDpiForSystem` / `GetDpiForWindow` keep answering
/// 96, which is what all five contexts agree on.
pub fn handle_set_process_dpi_awareness_context(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    /// `DPI_AWARENESS_CONTEXT_UNAWARE_GDISCALED` — the lowest predefined
    /// context (`(DPI_AWARENESS_CONTEXT)-5`). The five predefined contexts are
    /// `-1..=-5`, so an argument in that closed range is the documented set.
    const DPI_AWARENESS_CONTEXT_UNAWARE_GDISCALED: u64 = 0xFFFF_FFFF_FFFF_FFFB;

    let context = ctx.engine.read_rcx()?;
    if context < DPI_AWARENESS_CONTEXT_UNAWARE_GDISCALED {
        // Anything else — including NULL — is `ERROR_INVALID_PARAMETER`.
        ctx.state.process.last_error = ERROR_INVALID_PARAMETER;
        return ctx.finish(0);
    }
    ctx.finish(1)
}

// ── The delay-loaded USER32 surface ────────────────────────────────────────
//
// `VSCodium.exe` (Chromium) delay-loads these `USER32.dll` exports, and its
// `__delayLoadHelper2` turns a missing one into `ERROR_PROC_NOT_FOUND`, which
// aborts the process while it is still starting. None of them is hot: several
// exist only so a caller can ask a question this session has one honest answer
// for, and the rest are no-ops whose Windows contract is "the call succeeded
// and nothing observable happened".

/// Handles `USER32.dll!GetCaretBlinkTime` — the Windows default blink period.
///
/// `GetCaretBlinkTime` answers `INFINITE` when no caret blinks; the caret in
/// WIE is painted by the EDIT control at the system default rate, so the
/// documented default (530 ms) is the honest answer.
pub fn handle_get_caret_blink_time(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(530)
}

/// Handles `USER32.dll!GetMessagePos` — the message-position cursor snapshot.
///
/// The packed `x`/`y` of the last message WIE retrieved is not tracked, and
/// the callers that read it only format a point for logging; 0 is the value a
/// guest already has to tolerate for the first message in a queue.
pub fn handle_get_message_pos(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let (x, y) = ctx.state.cursor_pos().unwrap_or((0, 0));
    // MAKELONG keeps the low 16 bits of each half, sign included.
    ctx.finish(u64::from(x as u16) | (u64::from(y as u16) << 16))
}

/// Handles `USER32.dll!GetQueueStatus` — no queue-class flags are pending.
///
/// WIE's message queues are host-driven and `PeekMessage` is how a guest asks
/// what is waiting, so no caller can act on a hint that a class of messages
/// exists: 0 means "nothing queued", which is what an empty queue holds.
pub fn handle_get_queue_status(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(0)
}

/// Handles `USER32.dll!GetInputState`: whether a key or a click waits.
///
/// shortcut: any message counts, as in `MsgWaitForMultipleObjects`; a program
/// that polls this only looks at its queue once more.
pub fn handle_get_input_state(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let thread = ctx.state.current_tid();
    let waiting = ctx.state.thread_has_pending_message(thread);
    ctx.finish(u64::from(waiting))
}

/// Handles `USER32.dll!GetLastInputInfo` — report "now" as the last input time.
///
/// `LASTINPUTINFO` is `{ UINT cbSize; DWORD dwTime; }`; the caller's `cbSize`
/// is left alone and `dwTime` @0x04 is the tick count of the last input. WIE
/// has no idle timer, so the current tick is the value that keeps a guest's
/// idle computation at zero instead of at the host's uptime.
pub fn handle_get_last_input_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let info_va = read_arg(engine, ArgReg::Rcx, "GetLastInputInfo")?;
    if info_va == 0 {
        return ctx.finish(0);
    }
    let tick = u32::try_from(crate::kernel32::clock::tick_count_32()).unwrap_or(0);
    write_u32(
        engine,
        super::checked_address(info_va, 4, "LASTINPUTINFO.dwTime"),
        tick,
    )?;
    ctx.finish(1)
}

/// Handles `USER32.dll!GetCursorInfo` — the cursor is visible at the origin.
///
/// `CURSORINFO` is `{ DWORD cbSize; DWORD flags; HCURSOR hCursor; POINT
/// ptScreenPos; }` on Win64: `cbSize` @0x00 is the caller's, `flags` @0x04,
/// `hCursor` @0x08 and `ptScreenPos` @0x10. WIE draws the host cursor, so
/// there is no `HCURSOR` to hand back and the position is not mirrored; the
/// `CURSOR_SHOWING` flag is what a guest checks before it hides the cursor
/// itself.
pub fn handle_get_cursor_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    /// `CURSOR_SHOWING` (winuser.h) — the cursor is on the screen.
    const CURSOR_SHOWING: u32 = 0x0000_0001;
    let engine = &mut *ctx.engine;
    let info_va = read_arg(engine, ArgReg::Rcx, "GetCursorInfo")?;
    if info_va == 0 {
        return ctx.finish(0);
    }
    write_u32(
        engine,
        super::checked_address(info_va, 4, "CURSORINFO.flags"),
        CURSOR_SHOWING,
    )?;
    super::write_guest_u64(
        engine,
        super::checked_address(info_va, 8, "CURSORINFO.hCursor"),
        0,
    )?;
    super::write_guest_i32(
        engine,
        super::checked_address(info_va, 16, "CURSORINFO.ptScreenPos"),
        0,
    )?;
    super::write_guest_i32(
        engine,
        super::checked_address(info_va, 20, "CURSORINFO.ptScreenPos"),
        0,
    )?;
    ctx.finish(1)
}

/// Handles `USER32.dll!GetKeyboardLayoutNameW` — the en-US layout id.
///
/// `00000409` is the LCID `GetKeyboardLayout` reports everywhere else in this
/// tree, spelled the way `KL_NAMELENGTH` (9) expects: eight hex digits plus the
/// NUL. Nothing is written for a NULL buffer.
pub fn handle_get_keyboard_layout_name_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    /// `KL_NAMELENGTH` (winuser.h) — the buffer size the API requires.
    const KL_NAMELENGTH: usize = 9;
    let engine = &mut *ctx.engine;
    let buffer_va = read_arg(engine, ArgReg::Rcx, "GetKeyboardLayoutNameW")?;
    if buffer_va != 0 {
        super::write_guest_utf16_c_string(engine, buffer_va, KL_NAMELENGTH, "00000409")
            .context("failed to write GetKeyboardLayoutNameW buffer")?;
    }
    ctx.finish(1)
}

/// Handles `USER32.dll!GetKeyboardLayoutNameA` — the ANSI spelling of
/// [`handle_get_keyboard_layout_name_w`]; the name is plain hex digits.
pub fn handle_get_keyboard_layout_name_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    /// `KL_NAMELENGTH` (winuser.h) — the buffer size the API requires.
    const KL_NAMELENGTH: usize = 9;
    let engine = &mut *ctx.engine;
    let buffer_va = read_arg(engine, ArgReg::Rcx, "GetKeyboardLayoutNameA")?;
    if buffer_va != 0 {
        crate::guest_string::write_ansi_c_string(engine, buffer_va, KL_NAMELENGTH, "00000409")
            .context("failed to write GetKeyboardLayoutNameA buffer")?;
    }
    ctx.finish(1)
}

/// Handles `USER32.dll!MapVirtualKeyExW` — the `HKL`-taking spelling of
/// `MapVirtualKeyW`.
///
/// The third argument names the keyboard layout to translate against; WIE has
/// one layout, so the first two arguments are the whole question and this
/// answers exactly as `MapVirtualKeyW` does.
pub fn handle_map_virtual_key_ex_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    crate::user32::input::handle_map_virtual_key_a(ctx)
}

/// Handles `USER32.dll!SendMessageTimeoutW` — a synchronous send that reports
/// success with a NULL result.
///
/// Win64 ABI: `rcx`/`rdx`/`r8`/`r9` are `hWnd`, `Msg`, `wParam`, `lParam` and
/// the flags, timeout and `lpdwResult` follow on the stack, so `lpdwResult` is
/// argument 6. Nothing in this runtime services a message through
/// `SendMessage`, so 0 is the honest result — and the caller's timeout, the
/// only thing it could act on, never expires.
pub fn handle_send_message_timeout_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _window_handle = read_arg(engine, ArgReg::Rcx, "SendMessageTimeoutW")?;
    let _message = read_arg(engine, ArgReg::Rdx, "SendMessageTimeoutW")?;
    let _word_parameter = read_arg(engine, ArgReg::R8, "SendMessageTimeoutW")?;
    let _long_parameter = read_arg(engine, ArgReg::R9, "SendMessageTimeoutW")?;
    let result_va = crate::win64_args::arg(engine, 6)
        .context("failed to read SendMessageTimeoutW lpdwResult")?;
    if result_va != 0 {
        super::write_guest_u64(engine, result_va, 0)?;
    }
    ctx.finish(1)
}

/// Handles `USER32.dll!SendInput` — the injected events are accepted and
/// dropped.
///
/// The return value is the number of inputs inserted into the input stream, and
/// WIE has no host input queue to insert into; a guest that posts a synthetic
/// key and then pumps its own message loop still progresses, and the count is
/// what a caller compares against its array length to detect a partial send.
pub fn handle_send_input(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let count = ctx.engine.read_rcx()?;
    ctx.finish(count)
}

/// Handles `USER32.dll!AllowSetForegroundWindow` — the foreground lock is not
/// modelled, so any caller may set the foreground window.
pub fn handle_allow_set_foreground_window(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let _process = ctx.engine.read_rcx()?;
    ctx.finish(1)
}

/// Handles `USER32.dll!ChangeWindowMessageFilterEx` — no UIPI filter exists to
/// change.
pub fn handle_change_window_message_filter_ex(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let _window_handle = ctx.engine.read_rcx()?;
    let _message = ctx.engine.read_rdx()?;
    let _action = ctx.engine.read_r8()?;
    let _change_info = ctx.engine.read_r9()?;
    ctx.finish(1)
}

/// Handles `USER32.dll!EnumThreadWindows` — nothing to enumerate, success.
// shortcut: the callback is never called, use `enum_caret::enumerate_windows`
// when a guest needs its thread's windows
pub fn handle_enum_thread_windows(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _thread_id = ctx.engine.read_rcx()?;
    let _callback = ctx.engine.read_rdx()?;
    let _long_parameter = ctx.engine.read_r8()?;
    ctx.finish(1)
}

/// Handles `USER32.dll!WindowFromPoint` — the deepest visible window at a
/// screen point, or NULL. The 8-byte `POINT` arrives by value in RCX.
pub fn handle_window_from_point(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let point = ctx.engine.read_rcx()?;
    // Two signed 32-bit halves, `x` in the low one.
    let (mut x, mut y) = (point as i32, (point >> 32) as i32);
    let (_, z_order) = ctx.state.present().channel.z_snapshot();
    let windows = &ctx.state.window_state().windows;
    let contains = |window: &crate::WindowRecord, x: i32, y: i32| {
        window.visible
            && x >= window.x
            && y >= window.y
            && x < window.x.saturating_add(window.width)
            && y < window.y.saturating_add(window.height)
    };
    let mut hit = z_order.iter().rev().find_map(|top| {
        windows
            .iter()
            .find(|window| window.handle.as_u64() == *top && contains(window, x, y))
    });
    let mut deepest = 0;
    while let Some(window) = hit {
        deepest = window.handle.as_u64();
        x = x.saturating_sub(window.x);
        y = y.saturating_sub(window.y);
        hit = windows
            .iter()
            .rev()
            .find(|child| child.parent_handle == window.handle && contains(child, x, y));
    }
    ctx.finish(deepest)
}

/// Handles `USER32.dll!ChildWindowFromPointEx(hwnd, POINT, flags)` — the
/// topmost direct child at a client point that `flags` does not skip, `hwnd`
/// itself when no child is there, or NULL outside `hwnd`.
pub fn handle_child_window_from_point_ex(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    const CWP_SKIPINVISIBLE: u64 = 1;
    const CWP_SKIPDISABLED: u64 = 2;
    const CWP_SKIPTRANSPARENT: u64 = 4;
    const WS_EX_TRANSPARENT: u32 = 0x20;
    let parent = ctx.engine.read_rcx()?;
    let point = ctx.engine.read_rdx()?;
    let flags = ctx.engine.read_r8()?;
    // Two signed 32-bit halves, `x` in the low one.
    let (x, y) = (point as i32, (point >> 32) as i32);
    let windows = &ctx.state.window_state().windows;
    let inside = |left: i32, top: i32, window: &crate::WindowRecord| {
        x >= left
            && y >= top
            && x < left.saturating_add(window.width)
            && y < top.saturating_add(window.height)
    };
    let Some(owner) = windows
        .iter()
        .find(|window| window.handle.as_u64() == parent && inside(0, 0, window))
    else {
        return ctx.finish(0);
    };
    let child = windows.iter().rev().find(|child| {
        child.parent_handle == owner.handle
            && inside(child.x, child.y, child)
            && (flags & CWP_SKIPINVISIBLE == 0 || child.visible)
            && (flags & CWP_SKIPDISABLED == 0 || child.style & WS_DISABLED == 0)
            && (flags & CWP_SKIPTRANSPARENT == 0 || child.extended_style & WS_EX_TRANSPARENT == 0)
    });
    let hit = child.unwrap_or(owner).handle.as_u64();
    ctx.finish(hit)
}

/// Handles `USER32.dll!GetWindowRgn` — the window has no region.
///
/// 0 is `ERROR`, the documented answer for a window with no window region —
/// WIE keeps no region (see [`handle_set_window_rgn`]) and the host draws the
/// full rectangle.
pub fn handle_get_window_rgn(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _window_handle = ctx.engine.read_rcx()?;
    let _region = ctx.engine.read_rdx()?;
    ctx.finish(0)
}

/// Handles `USER32.dll!GetGuiResources` — no USER/GDI handle counts.
///
/// 0 is what Windows returns for a handle that is not a process, and a caller
/// that measures its own resource growth only logs the number.
pub fn handle_get_gui_resources(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _process = ctx.engine.read_rcx()?;
    let _flags = ctx.engine.read_rdx()?;
    ctx.finish(0)
}

/// Handles `USER32.dll!IsWindowArranged` — no window is arranged (Snap).
///
/// The API asks whether a window is snapped side-by-side; WIE's presenter does
/// not arrange windows, so FALSE is the answer for every handle.
pub fn handle_is_window_arranged(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _window_handle = ctx.engine.read_rcx()?;
    ctx.finish(0)
}

/// Handles `USER32.dll!GetLayeredWindowAttributes` — no layered state is kept.
///
/// [`handle_set_layered_window_attributes`] accepts the call and records
/// nothing (the host composites the window opaquely), so there is nothing to
/// read back and FALSE is what Windows answers for a window that is not
/// layered.
pub fn handle_get_layered_window_attributes(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let _window_handle = ctx.engine.read_rcx()?;
    let _color_key = ctx.engine.read_rdx()?;
    let _alpha = ctx.engine.read_r8()?;
    let _flags = ctx.engine.read_r9()?;
    ctx.finish(0)
}

/// Handles `USER32.dll!SetWindowDisplayAffinity` — accepted; nothing is
/// excluded from capture.
pub fn handle_set_window_display_affinity(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let _window_handle = ctx.engine.read_rcx()?;
    let _affinity = ctx.engine.read_rdx()?;
    ctx.finish(1)
}

/// Handles `USER32.dll!UpdateLayeredWindow` — the pixels are not composited by
/// the guest, so the update is accepted without effect.
pub fn handle_update_layered_window(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let hwnd = ctx.engine.read_rcx()?;
    let ppt_dst = ctx.engine.read_r8()?;
    let psize = ctx.engine.read_r9()?;
    let hdc_src = crate::win64_args::arg(ctx.engine, 4)?;
    let ppt_src = crate::win64_args::arg(ctx.engine, 5)?;
    crate::gdi32::blit::update_layered_window_surface(ctx, hwnd, ppt_dst, psize, hdc_src, ppt_src)?;
    ctx.finish(1)
}

/// Handles `USER32.dll!UpdateLayeredWindowIndirect(HWND, const UPDATELAYEREDWINDOWINFO *)`.
pub fn handle_update_layered_window_indirect(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let hwnd = ctx.engine.read_rcx()?;
    let info_va = ctx.engine.read_rdx()?;
    if info_va == 0 {
        return ctx.finish(0);
    }
    let ppt_dst = crate::guest_memory::read_u64(ctx.engine, info_va.wrapping_add(16))?;
    let psize = crate::guest_memory::read_u64(ctx.engine, info_va.wrapping_add(24))?;
    let hdc_src = crate::guest_memory::read_u64(ctx.engine, info_va.wrapping_add(32))?;
    let ppt_src = crate::guest_memory::read_u64(ctx.engine, info_va.wrapping_add(40))?;
    crate::gdi32::blit::update_layered_window_surface(ctx, hwnd, ppt_dst, psize, hdc_src, ppt_src)?;
    ctx.finish(1)
}

/// Handles `USER32.dll!PrintWindow` — a window is never rendered into a DC.
pub fn handle_print_window(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _window_handle = ctx.engine.read_rcx()?;
    let _device_context = ctx.engine.read_rdx()?;
    let _flags = ctx.engine.read_r8()?;
    ctx.finish(0)
}

/// Handles `USER32.dll!OpenInputDesktop` — there is no second desktop to open.
///
/// WIE models exactly one interactive desktop and hands out
/// [`super::FAKE_DESKTOP_HANDLE`] through `GetThreadDesktop`; 0 with
/// `ERROR_ACCESS_DENIED` is what Windows reports when the input desktop cannot
/// be opened, which is the failure a caller here is written to handle.
pub fn handle_open_input_desktop(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _flags = ctx.engine.read_rcx()?;
    let _inherit = ctx.engine.read_rdx()?;
    let _access = ctx.engine.read_r8()?;
    ctx.finish(0)
}

/// Handles `USER32.dll!NotifyWinEvent` — no accessibility client is listening.
pub fn handle_notify_win_event(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _event = ctx.engine.read_rcx()?;
    let _window_handle = ctx.engine.read_rdx()?;
    let _object_id = ctx.engine.read_r8()?;
    let _child_id = ctx.engine.read_r9()?;
    ctx.finish(0)
}

/// Handles `USER32.dll!SetWinEventHook` — no hook is installed, so the handle
/// is NULL.
///
/// The events WIE could raise are the ones it already delivers to the guest's
/// own `WndProc`; a NULL hook leaves the caller on its polling path instead of
/// waiting for an event that never fires.
pub fn handle_set_win_event_hook(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _event_min = ctx.engine.read_rcx()?;
    let _event_max = ctx.engine.read_rdx()?;
    let _module = ctx.engine.read_r8()?;
    let _callback = ctx.engine.read_r9()?;
    ctx.finish(0)
}

/// Handles `USER32.dll!UnhookWinEvent` — TRUE for any handle, since no hook was
/// ever installed.
pub fn handle_unhook_win_event(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _hook = ctx.engine.read_rcx()?;
    ctx.finish(1)
}

/// Handles `USER32.dll!SetMenuDefaultItem` — accepted; the default item is what
/// `WM_GETDLGCODE` / `BS_DEFPUSHBUTTON` already decide for a dialog.
pub fn handle_set_menu_default_item(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _menu = ctx.engine.read_rcx()?;
    let _item = ctx.engine.read_rdx()?;
    let _position = ctx.engine.read_r8()?;
    ctx.finish(1)
}

/// Handles `USER32.dll!DrawFocusRect` — the focus rectangle is host-drawn.
pub fn handle_draw_focus_rect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _device_context = ctx.engine.read_rcx()?;
    let _rect = ctx.engine.read_rdx()?;
    ctx.finish(1)
}

/// Handles `USER32.dll!DrawFrameControl` — a frame control is drawn by the host
/// presenter, so the call is accepted without painting.
pub fn handle_draw_frame_control(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _device_context = ctx.engine.read_rcx()?;
    let _rect = ctx.engine.read_rdx()?;
    let _type = ctx.engine.read_r8()?;
    let _state = ctx.engine.read_r9()?;
    ctx.finish(1)
}

/// Handles `USER32.dll!DisplayConfigGetDeviceInfo` — the query is unsupported.
///
/// `QueryDisplayConfig` already answers this session's one path and mode
/// ([`super::display::handle_query_display_config`]); the per-device detail a
/// caller asks for next has no source here, and `ERROR_NOT_SUPPORTED` (50) is
/// the documented answer that sends it back to the CCD enumeration it already
/// has.
pub fn handle_display_config_get_device_info(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    /// `ERROR_NOT_SUPPORTED` (winerror.h).
    const ERROR_NOT_SUPPORTED: u64 = 50;
    let _request = ctx.engine.read_rcx()?;
    ctx.finish(ERROR_NOT_SUPPORTED)
}

/// Handles `USER32.dll!CloseTouchInputHandle` — touch input is never delivered,
/// so the close succeeds.
pub fn handle_close_touch_input_handle(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let _handle = ctx.engine.read_rcx()?;
    ctx.finish(1)
}

/// Handles `USER32.dll!RegisterPointerDeviceNotifications` — accepted; no
/// pointer device is ever added or removed.
pub fn handle_register_pointer_device_notifications(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let _window_handle = ctx.engine.read_rcx()?;
    let _notify_range = ctx.engine.read_rdx()?;
    ctx.finish(1)
}

/// Handles `USER32.dll!GetPointerDevices` — there are no pointer devices.
///
/// `BOOL GetPointerDevices(UINT32 *deviceCount, POINTER_DEVICE_INFO
/// *pointerDevices)`: `deviceCount` is written before the array, so a caller
/// that asked for the count only receives 0 and keeps its own array untouched.
pub fn handle_get_pointer_devices(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let count_va = read_arg(engine, ArgReg::Rcx, "GetPointerDevices")?;
    let _devices = read_arg(engine, ArgReg::Rdx, "GetPointerDevices")?;
    if count_va != 0 {
        write_u32(engine, count_va, 0)?;
    }
    ctx.finish(1)
}

/// Handles `USER32.dll!GetPointerDevice` — no such device.
pub fn handle_get_pointer_device(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _device = ctx.engine.read_rcx()?;
    let _info = ctx.engine.read_rdx()?;
    ctx.finish(0)
}

/// Handles `USER32.dll!GetPointerPenInfo` — no pen input exists.
pub fn handle_get_pointer_pen_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _pointer_id = ctx.engine.read_rcx()?;
    let _info = ctx.engine.read_rdx()?;
    ctx.finish(0)
}

/// Handles `USER32.dll!GetPointerType` — no pointer type to report for an id
/// this runtime never issued.
pub fn handle_get_pointer_type(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _pointer_id = ctx.engine.read_rcx()?;
    let _pointer_type = ctx.engine.read_rdx()?;
    ctx.finish(0)
}

#[cfg(test)]
mod delay_load_tests {
    use super::{
        handle_get_caret_blink_time, handle_get_cursor_info, handle_get_keyboard_layout_name_w,
        handle_get_last_input_info, handle_get_pointer_devices, handle_map_virtual_key_ex_w,
        handle_send_message_timeout_w,
    };
    use crate::test_support::{test_engine, test_environment, test_state_with_bump_heap};
    use crate::{HandlerContext, WinApiHandlerResult, WinApiState};
    use wie_cpu::{CpuEngine, IcedCpu};

    /// 0x100_0000 + 0x1_0000 - 0x100 (leave room for a dummy return address).
    const STACK_TOP: u64 = 0x100_FF00;
    /// Guest scratch buffers, inside the mapped test pages.
    const INFO: u64 = 0x3000;
    const NAME: u64 = 0x3100;
    const COUNT: u64 = 0x3200;

    fn call(
        engine: &mut IcedCpu,
        state: &mut WinApiState,
        handler: fn(&mut HandlerContext<'_>) -> anyhow::Result<WinApiHandlerResult>,
        args: &[u64],
    ) -> u64 {
        engine
            .write_rcx(args.first().copied().unwrap_or(0))
            .expect("rcx");
        engine
            .write_rdx(args.get(1).copied().unwrap_or(0))
            .expect("rdx");
        engine
            .write_r8(args.get(2).copied().unwrap_or(0))
            .expect("r8");
        engine
            .write_r9(args.get(3).copied().unwrap_or(0))
            .expect("r9");
        engine.write_rsp(STACK_TOP).expect("rsp");
        // The two stack argument slots zeroed here are the ones the census
        // probe zeroes; anything deeper is written by the test that needs it.
        for slot in [STACK_TOP + 0x28, STACK_TOP + 0x30] {
            engine
                .mem_write(slot, &0_u64.to_le_bytes())
                .expect("stack argument");
        }
        handler(&mut HandlerContext::new(engine, test_environment(), state))
            .expect("handler should succeed")
            .return_value
    }

    fn read_u32(engine: &mut IcedCpu, address: u64) -> u32 {
        let mut bytes = [0_u8; 4];
        engine.mem_read(address, &mut bytes).expect("read u32");
        u32::from_le_bytes(bytes)
    }

    /// The blink period is the documented Windows default: Chromium reads it to
    /// time its own caret animation, and 0/INFINITE would make it spin.
    #[test]
    fn get_caret_blink_time_reports_the_windows_default() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        assert_eq!(
            call(&mut engine, &mut state, handle_get_caret_blink_time, &[]),
            530
        );
    }

    /// `GetLastInputInfo` fills `dwTime` and leaves the caller's `cbSize` alone;
    /// a NULL struct is the documented FALSE.
    #[test]
    fn get_last_input_info_writes_the_current_tick() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        engine
            .mem_write(INFO, &8_u32.to_le_bytes())
            .expect("cbSize");

        assert_eq!(
            call(&mut engine, &mut state, handle_get_last_input_info, &[INFO]),
            1
        );
        assert_eq!(read_u32(&mut engine, INFO), 8, "cbSize is the caller's");
        assert_eq!(
            read_u32(&mut engine, INFO + 4),
            u32::try_from(crate::kernel32::clock::tick_count_32()).expect("tick fits u32")
        );
        assert_eq!(
            call(&mut engine, &mut state, handle_get_last_input_info, &[0]),
            0,
            "a NULL struct fails"
        );
    }

    /// `GetCursorInfo` reports a visible cursor and no `HCURSOR`.
    #[test]
    fn get_cursor_info_reports_a_visible_cursor() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();

        assert_eq!(
            call(&mut engine, &mut state, handle_get_cursor_info, &[INFO]),
            1
        );
        assert_eq!(read_u32(&mut engine, INFO + 4), 1, "CURSOR_SHOWING");
        let mut cursor = [0_u8; 8];
        engine
            .mem_read(INFO + 8, &mut cursor)
            .expect("read hCursor");
        assert_eq!(u64::from_le_bytes(cursor), 0, "the host owns the cursor");
        assert_eq!(read_u32(&mut engine, INFO + 16), 0, "ptScreenPos.x");
        assert_eq!(read_u32(&mut engine, INFO + 20), 0, "ptScreenPos.y");
        assert_eq!(
            call(&mut engine, &mut state, handle_get_cursor_info, &[0]),
            0,
            "a NULL struct fails"
        );
    }

    /// The layout name is the en-US id every other keyboard answer reports.
    #[test]
    fn get_keyboard_layout_name_reports_en_us() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();

        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_get_keyboard_layout_name_w,
                &[NAME]
            ),
            1
        );
        let mut bytes = [0_u8; 18];
        engine.mem_read(NAME, &mut bytes).expect("read layout name");
        let units: Vec<u16> = bytes
            .chunks(2)
            .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
            .collect();
        let name = String::from_utf16_lossy(&units[..units.len() - 1]);
        assert_eq!(name, "00000409");
        assert_eq!(*units.last().expect("NUL"), 0, "the name is NUL-terminated");
    }

    /// `MapVirtualKeyExW` is `MapVirtualKeyW` with an ignored layout.
    #[test]
    fn map_virtual_key_ex_w_agrees_with_the_plain_spelling() {
        const VK_TO_VSC: u64 = 0;
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        // VK_Y (0x59) -> make code 0x15; the `HKL` in R8 is ignored.
        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_map_virtual_key_ex_w,
                &[0x59, VK_TO_VSC, 0x0409_0409]
            ),
            0x15
        );
    }

    /// `SendMessageTimeoutW` answers TRUE and zeroes the caller's result slot.
    #[test]
    fn send_message_timeout_w_reports_success_with_a_null_result() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        engine
            .mem_write(INFO, &0xAA_u64.to_le_bytes())
            .expect("result slot");
        engine.write_rsp(STACK_TOP).expect("rsp");
        // `lpdwResult` is argument 6: STACK_TOP + 8 return address + 4 * 8 for
        // the stack-passed flags and timeout.
        engine
            .mem_write(STACK_TOP + 0x38, &INFO.to_le_bytes())
            .expect("lpdwResult");

        assert_eq!(
            call(&mut engine, &mut state, handle_send_message_timeout_w, &[]),
            1
        );
        let mut result = [0_u8; 8];
        engine.mem_read(INFO, &mut result).expect("read result");
        assert_eq!(u64::from_le_bytes(result), 0);
    }

    /// No pointer device exists, so the count query answers 0 and TRUE.
    #[test]
    fn get_pointer_devices_reports_no_devices() {
        let mut engine = test_engine();
        let mut state = test_state_with_bump_heap();
        engine
            .mem_write(COUNT, &7_u32.to_le_bytes())
            .expect("device count");

        assert_eq!(
            call(
                &mut engine,
                &mut state,
                handle_get_pointer_devices,
                &[COUNT, 0]
            ),
            1
        );
        assert_eq!(read_u32(&mut engine, COUNT), 0);
    }

    /// Every `USER32.dll` export `VSCodium.exe` delay-loads resolves through
    /// the oracle `GetProcAddress` consults — the miss that reaches a guest as
    /// `ERROR_PROC_NOT_FOUND` and aborts Chromium's startup.
    #[test]
    fn every_delay_loaded_export_is_reported_implemented() {
        const DELAY_LOADED: &[&str] = &[
            "GetCaretBlinkTime",
            "GetMessagePos",
            "GetQueueStatus",
            "GetLastInputInfo",
            "GetCursorInfo",
            "GetKeyboardLayoutNameW",
            "MapVirtualKeyExW",
            "ToUnicodeEx",
            "SendMessageTimeoutW",
            "SendInput",
            "MessageBeep",
            "CharUpperA",
            "EqualRect",
            "IsRectEmpty",
            "OffsetRect",
            "SetRectEmpty",
            "AllowSetForegroundWindow",
            "ChangeWindowMessageFilterEx",
            "SetParent",
            "FindWindowExW",
            "EnumThreadWindows",
            "WindowFromPoint",
            "GetWindowRgn",
            "GetGuiResources",
            "IsWindowArranged",
            "GetLayeredWindowAttributes",
            "SetWindowDisplayAffinity",
            "UpdateLayeredWindow",
            "PrintWindow",
            "OpenInputDesktop",
            "NotifyWinEvent",
            "SetWinEventHook",
            "UnhookWinEvent",
            "SetMenuDefaultItem",
            "CopyIcon",
            "GetIconInfo",
            "DrawFocusRect",
            "DrawFrameControl",
            "FrameRect",
            "InvertRect",
            "DisplayConfigGetDeviceInfo",
            "CloseTouchInputHandle",
            "RegisterPointerDeviceNotifications",
            "GetPointerDevices",
            "GetPointerDevice",
            "GetPointerPenInfo",
            "GetPointerType",
            "OpenClipboard",
            "CloseClipboard",
            "EmptyClipboard",
            "GetClipboardData",
            "SetClipboardData",
            "EnumClipboardFormats",
            "GetClipboardFormatNameW",
            "RegisterClipboardFormatW",
        ];

        let missing: Vec<&str> = DELAY_LOADED
            .iter()
            .copied()
            .filter(|name| !crate::is_winapi_implemented("user32.dll", name))
            .collect();

        assert!(
            missing.is_empty(),
            "{} delay-loaded USER32 export(s) resolve to ERROR_PROC_NOT_FOUND: {missing:?}",
            missing.len()
        );
    }
}

/// Handles `USER32.dll!IsTouchWindow(hwnd, PULONG flags)` — no window is ever
/// registered for touch, so `FALSE` with the flags cleared.
pub fn handle_is_touch_window(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let flags_va = ctx.engine.read_rdx()?;
    if flags_va != 0 {
        write_u32(&mut *ctx.engine, flags_va, 0)?;
    }
    ctx.finish(0)
}

/// Handles the calls that only opt a window or the process into something WIE
/// never delivers — `RegisterTouchWindow`, `UnregisterTouchWindow`,
/// `SkipPointerFrameMessages`, `EnableNonClientDpiScaling`,
/// `SetDisplayAutoRotationPreferences`: accepted, `TRUE`.
pub fn handle_accept_true(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(1)
}

/// Handles the `GetPointer*` queries — no `WM_POINTER*` message is ever sent,
/// so no pointer id the guest holds is valid: `FALSE`, `ERROR_INVALID_PARAMETER`.
pub fn handle_get_pointer_no_pointer(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.state.process.last_error = ERROR_INVALID_PARAMETER;
    ctx.finish(0)
}
