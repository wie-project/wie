//! USER32 boot-surface stubs (Phase 2): the display/keyboard/clipboard/raw
//! input names DOOM Retro / SDL2 probe at startup. Honest minimal state where
//! cheap; no-op success where the operation has no host counterpart.

use super::{Context, HandlerContext, Result, WinApiHandlerResult, low_i32};
use crate::capability::PresentAccess;
use crate::guest_layout::WinPoint;
use crate::guest_memory::write_u32;
use crate::win64_args::{ArgReg, read_arg};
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
/// Handles `USER32.dll!DestroyCursor` — TRUE for a cursor handle.
///
/// WIE's cursors are one shared fake handle
/// ([`super::FAKE_CURSOR_HANDLE`]): `LoadCursorA/W` hands the same value to
/// every caller and nothing is per-cursor, so there is nothing to free. That
/// matches the Windows contract for a cursor the caller does not own —
/// `DestroyCursor` must not destroy a shared cursor and still reports success —
/// and a NULL handle is the failure Windows reports for it.
pub fn handle_destroy_cursor(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let cursor = ctx.engine.read_rcx()?;
    if cursor == 0 {
        return ctx.finish(0);
    }
    tracing::debug!(target: "wiegui", cursor, "DestroyCursor");
    ctx.finish(1)
}
/// Handles `USER32.dll!CopyImage` — no image copying; returns NULL.
pub fn handle_copy_image(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _image = ctx.engine.read_rcx()?;
    let _type = ctx.engine.read_rdx()?;
    let _cx = ctx.engine.read_r8()?;
    let _cy = ctx.engine.read_r9()?;
    ctx.finish(0)
}
/// Handles `USER32.dll!CreateIconFromResource` — returns NULL.
pub fn handle_create_icon_from_resource(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let _bits = ctx.engine.read_rcx()?;
    let _bytes = ctx.engine.read_rdx()?;
    let _load = ctx.engine.read_r8()?;
    let _version = ctx.engine.read_r9()?;
    ctx.finish(0)
}
/// Handles `USER32.dll!CreateIconIndirect` — returns NULL.
pub fn handle_create_icon_indirect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _icon_info = ctx.engine.read_rcx()?;
    ctx.finish(0)
}
/// Write the session's single DEVMODEW at `mode_va`.
///
/// Shared by `EnumDisplaySettingsW` and `EnumDisplaySettingsExW`, which differ
/// only in the flags word the second one takes (and WIE's one mode reports the
/// same way with or without `EDS_RAWMODE`).
fn write_devmode_w(
    engine: &mut dyn wie_cpu::CpuEngine,
    mode_va: u64,
    display: crate::state::DisplayMetrics,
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
    // dmPosition = {0,0} (already zeroed), dmDisplayOrientation = DMDO_DEFAULT (0).
    buf[0xA8..0xAC].copy_from_slice(&32_u32.to_le_bytes()); // dmBitsPerPel
    let pels_width = u32::try_from(display.width).unwrap_or(0);
    let pels_height = u32::try_from(display.height).unwrap_or(0);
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
    let _device = engine.read_rcx()?;
    let mode_index = read_arg(engine, ArgReg::Rdx, "EnumDisplaySettingsW")?;
    let mode_va = read_arg(engine, ArgReg::R8, "EnumDisplaySettingsW")?;
    if !is_reported_mode(mode_index) || mode_va == 0 {
        return ctx.finish(0);
    }
    write_devmode_w(engine, mode_va, display)?;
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
    let _device = engine.read_rcx()?;
    let mode_index = read_arg(engine, ArgReg::Rdx, "EnumDisplaySettingsExW")?;
    let mode_va = read_arg(engine, ArgReg::R8, "EnumDisplaySettingsExW")?;
    let _flags = read_arg(engine, ArgReg::R9, "EnumDisplaySettingsExW")?;
    if !is_reported_mode(mode_index) || mode_va == 0 {
        return ctx.finish(0);
    }
    write_devmode_w(engine, mode_va, display)?;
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
    let _device = engine.read_rcx()?;
    let mode_index = read_arg(engine, ArgReg::Rdx, "EnumDisplaySettingsA")?;
    let mode_va = read_arg(engine, ArgReg::R8, "EnumDisplaySettingsA")?;
    // ENUM_CURRENT_SETTINGS is -1 (0xFFFFFFFF); ENUM_REGISTRY_SETTINGS is -2.
    if (mode_index != 0 && mode_index != 0xFFFF_FFFF) || mode_va == 0 {
        return ctx.finish(0);
    }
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
    // dmPosition = {0,0} (zeroed), dmDisplayOrientation = DMDO_DEFAULT (0).
    buf[0x68..0x6C].copy_from_slice(&32_u32.to_le_bytes()); // dmBitsPerPel
    let pels_width = u32::try_from(display.width).unwrap_or(0);
    let pels_height = u32::try_from(display.height).unwrap_or(0);
    buf[0x6C..0x70].copy_from_slice(&pels_width.to_le_bytes()); // dmPelsWidth
    buf[0x70..0x74].copy_from_slice(&pels_height.to_le_bytes()); // dmPelsHeight
    buf[0x78..0x7C].copy_from_slice(&60_u32.to_le_bytes()); // dmDisplayFrequency
    engine
        .mem_write(mode_va, &buf)
        .context("failed to write DEVMODEA")?;
    ctx.finish(1)
}
/// Handles `USER32.dll!FlashWindowEx` — no-op success.
pub fn handle_flash_window_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _flash_info = ctx.engine.read_rcx()?;
    ctx.finish(1)
}
/// Handles `USER32.dll!GetClassInfoExW` — resolves the registered class and
/// fills the `WNDCLASSEXW` from its record.
pub fn handle_get_class_info_ex_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let _instance = engine.read_rcx()?;
    let class_name_va = read_arg(engine, ArgReg::Rdx, "GetClassInfoExW")?;
    let out_va = read_arg(engine, ArgReg::R8, "GetClassInfoExW")?;
    let class_name = super::read_guest_utf16_lossy(engine, class_name_va, 256)?;
    let identifier = super::WindowClassIdentifier::Name(class_name);
    let Some(record) = super::find_window_class(state, &identifier, true).cloned() else {
        return ctx.finish(0);
    };
    if out_va != 0 {
        let class = crate::guest_layout::WndClassEx {
            cb_size: 48,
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
    ctx.finish(1)
}
/// Handles `USER32.dll!GetClipboardSequenceNumber` — no clipboard changes.
pub fn handle_get_clipboard_sequence_number(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    ctx.finish(0)
}
/// Handles `USER32.dll!GetDoubleClickTime` — the Windows default (500 ms).
pub fn handle_get_double_click_time(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(500)
}
/// Handles `USER32.dll!GetKeyboardLayout` — a plausible default HKL (0).
pub fn handle_get_keyboard_layout(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _tid = ctx.engine.read_rcx()?;
    ctx.finish(0)
}
/// Handles `USER32.dll!GetMessageExtraInfo` — no extra info.
pub fn handle_get_message_extra_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(0)
}
/// Handles `USER32.dll!GetMessageTime` — no message timestamps kept.
pub fn handle_get_message_time(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(0)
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
    let _hwnd = ctx.engine.read_rcx()?;
    let _rect = ctx.engine.read_rdx()?;
    let _erase = ctx.engine.read_r8()?;
    ctx.finish(0)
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
/// Handles `USER32.dll!MsgWaitForMultipleObjects` — same wait semantics as
/// `WaitForMultipleObjects` (the message-wait flag is accepted and ignored).
pub fn handle_msg_wait_for_multiple_objects(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    crate::kernel32::handle_wait_for_multiple_objects(ctx)
}
/// Handles `USER32.dll!MsgWaitForMultipleObjectsEx`.
///
/// Its first four arguments sit exactly where `MsgWaitForMultipleObjects` puts
/// them — `nCount`, `pHandles`, `dwMilliseconds`, `dwWakeMask` — and only the
/// fifth (`dwFlags`, a stack argument) is extra, so this is the same wait. The
/// wake mask and the `MWMO_*` flags decide WHICH message interrupts the wait;
/// this runtime never wakes a parked wait on a message (see the arm above), so
/// they are read and ignored, and the answer matches that arm by construction.
pub fn handle_msg_wait_for_multiple_objects_ex(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    crate::user32::handle_msg_wait_for_multiple_objects(ctx)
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
    if !state.kernel.threads.by_tid.contains_key(&tid) {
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
/// Handles `USER32.dll!RegisterDeviceNotificationW` — no device notifications.
pub fn handle_register_device_notification_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let _recipient = ctx.engine.read_rcx()?;
    let _filter = ctx.engine.read_rdx()?;
    let _flags = ctx.engine.read_r8()?;
    ctx.finish(0)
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
/// Handles `USER32.dll!SystemParametersInfoA` / `SystemParametersInfoW`.
///
/// The common GET queries SDL probes are answered honestly (work area = the
/// session's DisplayMetrics full monitor — WIE emulates no taskbar, screen
/// saver inactive); unknown actions return FALSE.
pub fn handle_system_parameters_info_impl(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let display = ctx.state.display;
    let action = read_arg(engine, ArgReg::Rcx, "SystemParametersInfo")?;
    let param = read_arg(engine, ArgReg::Rdx, "SystemParametersInfo")?;
    let value_va = read_arg(engine, ArgReg::R8, "SystemParametersInfo")?;
    let _modify = engine.read_r9()?;
    const SPI_GETWORKAREA: u64 = 0x0030;
    const SPI_GETSCREENSAVEACTIVE: u64 = 0x0010;
    const SPI_GETPOWEROFFACTIVE: u64 = 0x0014;
    const SPI_GETSCREENSAVERTIMEOUT: u64 = 0x000E;
    const SPI_GETMOUSE: u64 = 0x0003;
    match action {
        SPI_GETWORKAREA if value_va != 0 => {
            // Full-monitor work area (no emulated taskbar).
            let mut rect_bytes = [0_u8; 16];
            rect_bytes[0..4].copy_from_slice(&0_i32.to_le_bytes());
            rect_bytes[4..8].copy_from_slice(&0_i32.to_le_bytes());
            rect_bytes[8..12].copy_from_slice(&display.width.to_le_bytes());
            rect_bytes[12..16].copy_from_slice(&display.height.to_le_bytes());
            engine
                .mem_write(value_va, &rect_bytes)
                .context("failed to write SPI work area")?;
            ctx.finish(1)
        }
        SPI_GETSCREENSAVEACTIVE | SPI_GETPOWEROFFACTIVE | SPI_GETSCREENSAVERTIMEOUT
            if value_va != 0 =>
        {
            write_u32(engine, value_va, 0)?;
            ctx.finish(1)
        }
        SPI_GETMOUSE if value_va != 0 => {
            // Three 32-bit mouse params (thresholds + acceleration).
            for i in 0_u64..3 {
                write_u32(engine, value_va.wrapping_add(i.wrapping_mul(4)), 0)?;
            }
            ctx.finish(1)
        }
        _ => {
            let _unused = param;
            ctx.finish(0)
        }
    }
}
/// Handles `USER32.dll!SystemParametersInfoA`.
pub fn handle_system_parameters_info_a(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    handle_system_parameters_info_impl(ctx)
}
/// Handles `USER32.dll!SystemParametersInfoW`.
pub fn handle_system_parameters_info_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    handle_system_parameters_info_impl(ctx)
}
/// Handles `USER32.dll!ToUnicode` — no keyboard translation; returns 0.
pub fn handle_to_unicode(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _vk = ctx.engine.read_rcx()?;
    let _scan = ctx.engine.read_rdx()?;
    let _keys = ctx.engine.read_r8()?;
    let _buffer = ctx.engine.read_r9()?;
    ctx.finish(0)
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

/// Handles `USER32.dll!GetDpiForSystem` — the 100% DPI
/// (`USER_DEFAULT_SCREEN_DPI`), matching `GetDpiForWindow`.
pub fn handle_get_dpi_for_system(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(96)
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
    use super::handle_msg_wait_for_multiple_objects_ex;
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
                handle_destroy_cursor,
                &[crate::user32::FAKE_CURSOR_HANDLE]
            ),
            1,
            "the shared cursor is left alone and the call succeeds"
        );
        assert_eq!(
            call(&mut engine, &mut state, handle_destroy_cursor, &[0]),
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
