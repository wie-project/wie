//! Window geometry, system metrics, scrolling, and move/resize/z-order helpers
//! (split from the former `window.rs`).

use super::class::{find_window, find_window_mut};
use super::pos::{SWP_NOACTIVATE, SWP_NOZORDER, WS_MAXIMIZE, WS_MINIMIZE};
use crate::guest_layout::{WinPoint, WinRect};
use crate::present::peer_windows::foreign_window;
use crate::user32::{
    COLOR_3DDKSHADOW, COLOR_ACTIVEBORDER, COLOR_ACTIVECAPTION, COLOR_APPWORKSPACE,
    COLOR_BACKGROUND, COLOR_BTNHIGHLIGHT, COLOR_BTNSHADOW, COLOR_BTNTEXT, COLOR_CAPTIONTEXT,
    COLOR_GRAYTEXT, COLOR_HIGHLIGHT, COLOR_HIGHLIGHTTEXT, COLOR_INACTIVEBORDER,
    COLOR_INACTIVECAPTION, COLOR_INFOBK, COLOR_MENUTEXT, COLOR_SCROLLBAR, COLOR_WINDOW,
    COLOR_WINDOWFRAME, COLOR_WINDOWTEXT, Context, FAKE_DESKTOP_WINDOW_HANDLE,
    FAKE_SYSTEM_COLOR_BRUSH_BASE, FAKE_WINDOW_HANDLE, HandlerContext, Result, WinApiHandlerResult,
    WinApiState, WindowPlacement, is_known_window, low_i32, read_u32, window_client_extent,
    with_typed_read, with_typed_write, write_guest_u32,
};
use crate::win64_args::{ArgReg, arg, read_arg};

/// Handles `USER32.dll!GetClientRect`.
pub fn handle_get_client_rect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let window_handle = read_arg(engine, ArgReg::Rcx, "GetClientRect")?;

    let rect_va = read_arg(engine, ArgReg::Rdx, "GetClientRect")?;

    let extent = if is_known_window(state, window_handle) {
        Some(window_client_extent(state, window_handle))
    } else {
        // Firefox's GPU process sizes its picture by the browser's window.
        foreign_window(window_handle, state.process.process_id)
            .map(|window| (window.width.max(0), window.height.max(0)))
    };
    let success = extent.is_some() && rect_va != 0;

    if let Some((width, height)) = extent.filter(|_| rect_va != 0) {
        // One shared-lock borrow instead of four per-field writes; the RECT
        // layout + pinned offsets live in `crate::guest_layout::WinRect`.
        with_typed_write::<WinRect, _, _>(engine, rect_va, |rect| {
            rect.left = 0;
            rect.top = 0;
            rect.right = width;
            rect.bottom = height;
            Ok(())
        })
        .context("failed to write GetClientRect RECT")?;
    }

    let return_value = u64::from(success);

    ctx.finish(return_value)
}
/// Handles `USER32.dll!ScreenToClient`.
pub fn handle_screen_to_client(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let window_handle = read_arg(engine, ArgReg::Rcx, "ScreenToClient")?;

    let point_va = read_arg(engine, ArgReg::Rdx, "ScreenToClient")?;

    if point_va == 0 {
        return ctx.finish(0);
    }

    let Some((origin_x, origin_y)) = window_screen_origin(state, window_handle) else {
        return ctx.finish(0);
    };

    let (x, y) =
        with_typed_read::<WinPoint, _, _>(engine, point_va, |point| Ok((point.x, point.y)))
            .context("failed to read POINT for ScreenToClient")?;

    let client_x = x
        .checked_sub(origin_x)
        .context("ScreenToClient x coordinate overflow")?;

    let client_y = y
        .checked_sub(origin_y)
        .context("ScreenToClient y coordinate overflow")?;

    with_typed_write::<WinPoint, _, _>(engine, point_va, |point| {
        point.x = client_x;
        point.y = client_y;
        Ok(())
    })
    .context("failed to write POINT for ScreenToClient")?;

    ctx.finish(1)
}
/// Handles `USER32.dll!ClientToScreen`.
pub fn handle_client_to_screen(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let window_handle = read_arg(engine, ArgReg::Rcx, "ClientToScreen")?;

    let point_va = read_arg(engine, ArgReg::Rdx, "ClientToScreen")?;

    if point_va == 0 {
        return ctx.finish(0);
    }

    let Some((origin_x, origin_y)) = window_screen_origin(state, window_handle) else {
        return ctx.finish(0);
    };

    let (x, y) =
        with_typed_read::<WinPoint, _, _>(engine, point_va, |point| Ok((point.x, point.y)))
            .context("failed to read POINT for ClientToScreen")?;

    let screen_x = x
        .checked_add(origin_x)
        .context("ClientToScreen x coordinate overflow")?;

    let screen_y = y
        .checked_add(origin_y)
        .context("ClientToScreen y coordinate overflow")?;

    with_typed_write::<WinPoint, _, _>(engine, point_va, |point| {
        point.x = screen_x;
        point.y = screen_y;
        Ok(())
    })
    .context("failed to write POINT for ClientToScreen")?;

    ctx.finish(1)
}

/// The screen-space origin of `window_handle`'s client area, or `None` when
/// the handle names no window.
///
/// `WindowRecord::x`/`y` are parent-relative, so a window's screen origin is
/// the sum of those offsets up the `parent_handle` chain. `FAKE_WINDOW_HANDLE`
/// has no record: the host window's own placement is its origin.
pub(crate) fn window_screen_origin(
    state: &mut WinApiState,
    window_handle: u64,
) -> Option<(i32, i32)> {
    if window_handle == FAKE_WINDOW_HANDLE {
        let window_state = state.window_state();
        return Some((window_state.window_x, window_state.window_y));
    }

    let own = find_window(state, window_handle).map(|it| (it.x, it.y, it.parent_handle));
    let Some((own_x, own_y, mut parent)) = own else {
        return foreign_window(window_handle, state.process.process_id)
            .map(|window| (window.x, window.y));
    };

    let (mut origin_x, mut origin_y) = (own_x, own_y);

    // Bounded so a corrupt parent chain cannot spin; real nesting is a
    // shallow tree, and `0`/self terminates the walk legitimately.
    for _ in 0..64 {
        let parent_handle = parent.as_u64();
        if parent_handle == 0 || parent_handle == window_handle {
            break;
        }
        let Some(ancestor) = find_window(state, parent_handle) else {
            break;
        };
        origin_x = origin_x.saturating_add(ancestor.x);
        origin_y = origin_y.saturating_add(ancestor.y);
        parent = ancestor.parent_handle;
    }

    Some((origin_x, origin_y))
}
/// Handles `USER32.dll!GetDesktopWindow`.
pub fn handle_get_desktop_window(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(FAKE_DESKTOP_WINDOW_HANDLE)
}
/// Handles `USER32.dll!GetSysColor`.
pub fn handle_get_sys_color(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let color_index = read_arg(engine, ArgReg::Rcx, "GetSysColor")?;

    let color = sys_colorref(u32::try_from(color_index).unwrap_or(u32::MAX));

    ctx.finish(u64::from(color))
}

/// What `GetSysColor` returns, here and from the in-guest table.
#[must_use]
pub fn sys_colorref(color_index: u32) -> u32 {
    crate::gdi32::swap_colorref(sys_color(color_index))
}

/// The classic Windows system-color table, as 0RGB.
///
/// Shared by [`sys_colorref`] and the WM_ERASEBKGND class-brush fill (a
/// `WNDCLASS.hbrBackground` of `COLOR_x + 1` resolves through the same table).
#[must_use]
pub(crate) fn sys_color(color_index: u32) -> u32 {
    match color_index {
        // Black: the background/frame and the three black text colors
        // (COLOR_MENUTEXT..=COLOR_CAPTIONTEXT is the contiguous 7..=9 run).
        COLOR_BACKGROUND | COLOR_WINDOWFRAME | COLOR_MENUTEXT | COLOR_WINDOWTEXT
        | COLOR_CAPTIONTEXT | COLOR_BTNTEXT => 0x0000_0000,
        // Accent: COLOR_ACTIVECAPTION / COLOR_HIGHLIGHT. #0078D7 as 0RGB (the
        // previous 0xD77830 was the B/R-swapped value and rendered orange).
        COLOR_ACTIVECAPTION | COLOR_HIGHLIGHT => 0x0000_78D7,

        // COLOR_INACTIVECAPTION.
        COLOR_INACTIVECAPTION => 0x00bf_bfbf,

        // White: COLOR_WINDOW, COLOR_HIGHLIGHTTEXT, COLOR_BTNHIGHLIGHT (the
        // 3D edge highlight).
        COLOR_WINDOW | COLOR_HIGHLIGHTTEXT | COLOR_BTNHIGHLIGHT => 0x00ff_ffff,

        // COLOR_ACTIVEBORDER, COLOR_INACTIVEBORDER.
        COLOR_ACTIVEBORDER | COLOR_INACTIVEBORDER => 0x00b4_b4b4,

        // COLOR_APPWORKSPACE.
        COLOR_APPWORKSPACE => 0x00ab_abab,

        // COLOR_BTNSHADOW.
        COLOR_BTNSHADOW => 0x00a0_a0a0,

        // COLOR_3DDKSHADOW (the darkest 3D edge).
        COLOR_3DDKSHADOW => 0x0069_6969,

        // COLOR_GRAYTEXT.
        COLOR_GRAYTEXT => 0x006d_6d6d,

        // COLOR_INFOBK — the tooltip background (#FFFFE1, Windows 2000+).
        COLOR_INFOBK => 0x00ff_ffe1,

        // COLOR_SCROLLBAR.
        COLOR_SCROLLBAR => 0x00c8_c8c8,

        // COLOR_MENU, COLOR_BTNFACE and neutral fallback.
        _ => 0x00f0_f0f0,
    }
}
/// Handles `USER32.dll!GetSysColorBrush`.
pub fn handle_get_sys_color_brush(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let color_index = read_arg(engine, ArgReg::Rcx, "GetSysColorBrush")?;

    let return_value = FAKE_SYSTEM_COLOR_BRUSH_BASE
        .checked_add(color_index)
        .context("GetSysColorBrush handle overflow")?;

    ctx.finish(return_value)
}
/// Handles `USER32.dll!SetRect`.
pub fn handle_set_rect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let rect_va = read_arg(engine, ArgReg::Rcx, "SetRect")?;

    let left_raw = read_arg(engine, ArgReg::Rdx, "SetRect")?;

    let top_raw = read_arg(engine, ArgReg::R8, "SetRect")?;

    let right_raw = read_arg(engine, ArgReg::R9, "SetRect")?;

    let bottom_raw = arg(engine, 4).context("failed to read SetRect bottom")?;

    let success = rect_va != 0;

    if success {
        with_typed_write::<WinRect, _, _>(engine, rect_va, |rect| {
            rect.left = low_i32(left_raw, "SetRect left")?;
            rect.top = low_i32(top_raw, "SetRect top")?;
            rect.right = low_i32(right_raw, "SetRect right")?;
            rect.bottom = low_i32(bottom_raw, "SetRect bottom")?;
            Ok(())
        })
        .context("failed to write RECT for SetRect")?;
    }

    let return_value = u64::from(success);

    ctx.finish(return_value)
}
/// The `WS_*` style of a window of any process.
fn window_style(state: &mut WinApiState, window_handle: u64) -> Option<u32> {
    let own = find_window(state, window_handle).map(|window| window.style);
    own.or_else(|| {
        foreign_window(window_handle, state.process.process_id).map(|window| window.style)
    })
}
/// Handles `USER32.dll!IsIconic`.
pub fn handle_is_iconic(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let window_handle = read_arg(&mut *ctx.engine, ArgReg::Rcx, "IsIconic")?;
    let return_value = u64::from(
        window_style(ctx.state, window_handle).is_some_and(|style| style & WS_MINIMIZE != 0),
    );

    ctx.finish(return_value)
}
/// Handles `USER32.dll!IsZoomed`.
pub fn handle_is_zoomed(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let window_handle = read_arg(&mut *ctx.engine, ArgReg::Rcx, "IsZoomed")?;
    let return_value = u64::from(
        window_style(ctx.state, window_handle).is_some_and(|style| style & WS_MAXIMIZE != 0),
    );

    ctx.finish(return_value)
}
/// Handles `USER32.dll!GetWindowThreadProcessId`.
pub fn handle_get_window_thread_process_id(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let window_handle = read_arg(engine, ArgReg::Rcx, "GetWindowThreadProcessId")?;

    let process_id_va = read_arg(engine, ArgReg::Rdx, "GetWindowThreadProcessId")?;

    let valid_window =
        is_known_window(state, window_handle) || window_handle == FAKE_DESKTOP_WINDOW_HANDLE;

    if !valid_window {
        // A handle is system-wide: another guest process may own it.
        let caller = state.process.process_id;
        let Some((process_id, thread_id)) =
            crate::present::peer_windows::foreign_owner(window_handle, caller)
        else {
            return ctx.finish(0);
        };
        if process_id_va != 0 {
            write_guest_u32(engine, process_id_va, process_id)?;
        }
        return ctx.finish(u64::from(thread_id));
    }

    // The PID is the same one `KERNEL32!GetCurrentProcessId` reports for this
    // session, so a guest that asserts `pid == GetCurrentProcessId()` holds —
    // Chromium's `WindowImpl::Init` does exactly that.
    if process_id_va != 0 {
        let process_id = state.process.process_id;

        write_guest_u32(engine, process_id_va, process_id)?;
    }

    // The owning thread created the window, so it is the queue that receives
    // its messages. A handle with no record (the fake window and the desktop)
    // belongs to the only running thread.
    let owner_tid = find_window(state, window_handle)
        .map(|window| window.owner_tid)
        .filter(|owner_tid| *owner_tid != 0);

    let thread_id = match owner_tid {
        Some(owner_tid) => u64::from(owner_tid),
        None => u64::from(state.kernel.threads.current_tid()),
    };

    ctx.finish(thread_id)
}
/// Handles `USER32.dll!GetDlgCtrlID`.
pub fn handle_get_dlg_ctrl_id(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let window_handle = read_arg(engine, ArgReg::Rcx, "GetDlgCtrlID")?;

    // A child window's control identifier is its menu handle (CreateWindowEx
    // stores the ID there). Unknown windows report -1 like real Windows.
    let return_value = if window_handle == FAKE_WINDOW_HANDLE {
        0
    } else {
        find_window(state, window_handle).map_or(u64::from(u32::MAX), |window| window.menu_handle)
    };

    ctx.finish(return_value)
}
/// Handles `USER32.dll!IsChild`.
pub fn handle_is_child(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let parent_handle = read_arg(engine, ArgReg::Rcx, "IsChild")?;

    let child_handle = read_arg(engine, ArgReg::Rdx, "IsChild")?;

    let return_value = u64::from(descends_from(state, child_handle, parent_handle));

    ctx.finish(return_value)
}

/// Whether `child` is `parent` or a descendant of `parent` (parent-chain walk).
fn descends_from(state: &mut WinApiState, child: u64, parent: u64) -> bool {
    if child == parent {
        return true;
    }
    let mut current = child;
    loop {
        let Some(window) = find_window(state, current) else {
            return false;
        };
        if window.parent_handle == crate::handles::Hwnd::from(parent) {
            return true;
        }
        if window.parent_handle == crate::handles::Hwnd::NULL
            || window.parent_handle == crate::handles::Hwnd::from(current)
        {
            return false;
        }
        current = window.parent_handle.as_u64();
    }
}
/// Handles `USER32.dll!GetWindow`: `GW_OWNER` only, NULL for the others.
pub fn handle_get_window(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const GW_OWNER: u32 = 4;
    let engine = &mut *ctx.engine;
    let window_handle = read_arg(engine, ArgReg::Rcx, "GetWindow")?;

    let command = read_arg(engine, ArgReg::Rdx, "GetWindow")?;

    let return_value = if command as u32 == GW_OWNER {
        super::class::owner_of(ctx.state, window_handle)
    } else {
        0
    };

    ctx.finish(return_value)
}
/// Handles `USER32.dll!AdjustWindowRectEx` — the rect comes back unchanged.
///
/// A WIE window has no non-client area: the macOS window draws the frame and
/// caption, the menu goes to the native menu bar, and the window record's
/// size *is* the client size (`GetClientRect`). Growing the rect by a classic
/// Windows frame made every app that sizes its window this way (Qt does) get
/// a client area 16x39 px larger than it painted, shown as black strips.
pub fn handle_adjust_window_rect_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let rect_va = read_arg(&mut *ctx.engine, ArgReg::Rcx, "AdjustWindowRectEx")?;
    ctx.finish(u64::from(rect_va != 0))
}
/// Handles `USER32.dll!AdjustWindowRect` — unchanged rect, as
/// [`handle_adjust_window_rect_ex`].
pub fn handle_adjust_window_rect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let rect_va = read_arg(&mut *ctx.engine, ArgReg::Rcx, "AdjustWindowRect")?;
    ctx.finish(u64::from(rect_va != 0))
}
/// Handles `USER32.dll!ScrollWindowEx` (no-op success stub).
pub fn handle_scroll_window_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _hwnd = read_arg(engine, ArgReg::Rcx, "ScrollWindowEx")?;

    // Returns TRUE on success.
    ctx.finish(1)
}
/// Size of the x64 `WINDOWPLACEMENT` struct in bytes: `UINT length` @0,
/// `UINT flags` @4, `UINT showCmd` @8, `POINT ptMinPosition` @12, `POINT
/// ptMaxPosition` @20, `RECT rcNormalPosition` @28 (44 bytes total).
///
/// Both placement handlers and their tests agree on this value: `Get` writes
/// it back as `length`, `Set` rejects structs below it.
pub(crate) const WINDOWPLACEMENT_LENGTH: u32 = 44;

/// How far the work area lies from the corner of the display `rect` is on.
///
/// The rectangle in a `WINDOWPLACEMENT` counts from the work area, except that
/// of a child or a tool window. VLC takes a window whose two rectangles differ
/// by anything else for one the user snapped, and stops resizing it.
fn workspace_offset(
    state: &mut WinApiState,
    window_handle: u64,
    (x, y, width, height): (i32, i32, i32, i32),
) -> (i32, i32) {
    const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
    if find_window(state, window_handle).is_some_and(|window| {
        window.style & crate::user32::WS_CHILD != 0 || window.extended_style & WS_EX_TOOLWINDOW != 0
    }) {
        return (0, 0);
    }
    let rect = crate::monitors::rect_of(x, y, width, height);
    let monitor = state.display.nearest_monitor(rect).1;
    (
        monitor.work.0.saturating_sub(monitor.rect.0),
        monitor.work.1.saturating_sub(monitor.rect.1),
    )
}

/// Handles `USER32.dll!GetWindowPlacement`.
pub fn handle_get_window_placement(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let window_handle = read_arg(engine, ArgReg::Rcx, "GetWindowPlacement")?;

    let placement_va = read_arg(engine, ArgReg::Rdx, "GetWindowPlacement")?;

    // Geometry comes from the window record when one exists; the legacy fake
    // window reads the single-window state fields (like MoveWindow).
    let placement = if window_handle == FAKE_WINDOW_HANDLE {
        let window = state.window_state();
        Some((
            window.window_x,
            window.window_y,
            window.window_width,
            window.window_height,
            1,
        ))
    } else {
        find_window(state, window_handle).map(|window| {
            // A maximized window still reports the rect it restores to.
            let (x, y, width, height) =
                window
                    .restore_rect
                    .unwrap_or((window.x, window.y, window.width, window.height));
            // SW_SHOWMINIMIZED / SW_SHOWMAXIMIZED / SW_SHOWNORMAL: Windows never
            // answers SW_HIDE, and programs hand the answer back to show a
            // window they created hidden.
            let show_cmd = if window.style & WS_MINIMIZE != 0 {
                2
            } else if window.style & WS_MAXIMIZE != 0 {
                3
            } else {
                1
            };
            (x, y, width, height, show_cmd)
        })
    };

    // `success` must mirror the `filter(|_| placement_va != 0)` gate on the
    // write path below: a known window with a NULL placement pointer fails in
    // both places, so no branch can ever write through the NULL pointer. Keep
    // the two pointer checks in lockstep if this is refactored.
    let success = placement.is_some() && placement_va != 0;

    if let Some((x, y, width, height, show_cmd)) = placement.filter(|_| placement_va != 0) {
        let (left, top) = workspace_offset(state, window_handle, (x, y, width, height));
        let (x, y) = (x.saturating_sub(left), y.saturating_sub(top));
        let right = x
            .checked_add(width)
            .context("GetWindowPlacement right coordinate overflow")?;

        let bottom = y
            .checked_add(height)
            .context("GetWindowPlacement bottom coordinate overflow")?;

        // One shared-lock borrow instead of ten per-field writes. The view
        // starts zeroed, so flags and the min/max positions read as zero —
        // the same bytes the old per-field path wrote explicitly.
        with_typed_write::<WindowPlacement, _, _>(engine, placement_va, |placement| {
            placement.length = WINDOWPLACEMENT_LENGTH;
            placement.show_cmd = show_cmd;
            placement.rc_left = x;
            placement.rc_top = y;
            placement.rc_right = right;
            placement.rc_bottom = bottom;
            Ok(())
        })
        .context("failed to write WINDOWPLACEMENT")?;
    }

    let return_value = u64::from(success);

    ctx.finish(return_value)
}
/// Handles `USER32.dll!SetWindowPlacement`.
pub fn handle_set_window_placement(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let window_handle = read_arg(engine, ArgReg::Rcx, "SetWindowPlacement")?;

    let placement_va = read_arg(engine, ArgReg::Rdx, "SetWindowPlacement")?;

    let known = window_handle == FAKE_WINDOW_HANDLE || find_window(state, window_handle).is_some();
    let mut success = known && placement_va != 0;

    if success {
        let length =
            read_u32(engine, placement_va).context("failed to read WINDOWPLACEMENT.length")?;

        // A length below the x64 WINDOWPLACEMENT size (a 32-bit struct) is
        // rejected, mirroring real Windows.
        success = length >= WINDOWPLACEMENT_LENGTH;
    }

    if success {
        // Read the whole struct with one shared-lock borrow instead of five
        // per-field reads. The length gate above (Set rejects a pre-44
        // 32-bit struct) still runs before the view is created.
        let (show_cmd, left, top, right, bottom) =
            with_typed_read::<WindowPlacement, _, _>(engine, placement_va, |placement| {
                Ok((
                    placement.show_cmd,
                    placement.rc_left,
                    placement.rc_top,
                    placement.rc_right,
                    placement.rc_bottom,
                ))
            })
            .context("failed to read WINDOWPLACEMENT")?;

        let width = right
            .checked_sub(left)
            .context("SetWindowPlacement width overflow")?;

        let height = bottom
            .checked_sub(top)
            .context("SetWindowPlacement height overflow")?;

        let offset = workspace_offset(state, window_handle, (left, top, width, height));
        let (left, top) = (left.saturating_add(offset.0), top.saturating_add(offset.1));

        // For a window that is, or becomes, maximized or minimized the rect is
        // the one to restore to, not where the window goes now.
        if let Some(window) = find_window_mut(state, window_handle)
            && window.parent_handle == crate::handles::Hwnd::NULL
            && (window.style & (WS_MINIMIZE | WS_MAXIMIZE) != 0
                || matches!(show_cmd, 2 | 3 | 6 | 7))
        {
            let rect = (left, top, width, height);
            if window.style & WS_MAXIMIZE != 0 {
                window.restore_rect = Some(rect);
            } else {
                (window.x, window.y, window.width, window.height) = rect;
                window.client_rect = (0, 0, width, height);
                if show_cmd != 3 {
                    state
                        .window_state()
                        .request_host_geometry(window_handle, rect);
                }
            }
            return match super::mgr::show_window(
                state,
                engine,
                window_handle,
                u64::from(show_cmd),
                1,
            )? {
                Some(request) => Err(crate::WinApiControlSignal::from(request).into()),
                None => ctx.finish(1),
            };
        }

        // The window learns its new geometry, then shows or hides. An app may
        // place its main window this way and never call ShowWindow.
        let outer_return = crate::OuterReturn::MovedThenShow {
            window_handle,
            command: u64::from(show_cmd),
        };
        // A hidden window does not paint.
        let redraw = if show_cmd == 0 {
            super::geom_ops::SWP_NOREDRAW
        } else {
            0
        };
        let request = match super::geom_ops::place_window(
            state,
            engine,
            window_handle,
            0,
            (left, top, width, height),
            SWP_NOZORDER | SWP_NOACTIVATE | redraw,
            outer_return,
        )? {
            Some(request) => Some(request),
            None if find_window(state, window_handle)
                .is_some_and(|window| window.visible == (show_cmd != 0)) =>
            {
                None
            }
            None => super::mgr::show_window(state, engine, window_handle, u64::from(show_cmd), 1)?,
        };
        if let Some(request) = request {
            return Err(crate::WinApiControlSignal::from(request).into());
        }
    }

    let return_value = u64::from(success);

    ctx.finish(return_value)
}
#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::{
        COLOR_INFOBK, FAKE_DESKTOP_WINDOW_HANDLE, FAKE_WINDOW_HANDLE, find_window_mut,
        handle_adjust_window_rect, handle_client_to_screen, handle_get_client_rect,
        handle_get_window_thread_process_id, handle_screen_to_client, sys_color,
    };
    use crate::user32::window_client_size;

    use crate::user32::read_i32;
    use wie_cpu::{CpuEngine, IcedCpu};

    use crate::user32::{
        CreateWindowRequest, WS_CHILD, WindowClassIdentifier, controls, create_window_record,
        handle_create_window_ex_a, handle_destroy_window, handle_move_window,
        handle_set_window_pos,
    };

    use crate::test_support::{test_engine, test_environment, test_state_with_bump_heap};
    use crate::{HandlerContext, WinApiState};

    // 0x100_0000 + 0x1_0000 - 0x100 (leave room for a dummy return address).
    const STACK_TOP: u64 = 0x100_FF00;
    /// A writable buffer address inside the mapped test memory (RECT writes).
    const RECT_BUF: u64 = 0x3000;
    /// The `GetWindowThreadProcessId` out-pointer (one `DWORD`).
    const PID_BUF: u64 = 0x3010;
    /// The `ScreenToClient`/`ClientToScreen` POINT (8 bytes).
    const POINT_BUF: u64 = 0x3020;
    /// Built-in EDIT control class (resolves to `ControlClassKind::Edit`).
    const EDIT_CLASS: &str = "Edit";

    /// Zero-heavy default state; the geometry handlers only touch the window
    /// records and the message queue.
    /// The shared bump-heap state, with the guest environment block left empty:
    /// no test in this module reads it, and the handlers are handed their own
    /// `WinApiEnvironment` instead.
    fn test_state() -> WinApiState {
        let mut state = test_state_with_bump_heap();
        state.process.environment.clear();
        state
    }

    /// Create a WS_CHILD window record (child windows skip class-menu
    /// resolution) with the given class name and initial size.
    fn push_child_window(state: &mut WinApiState, class: &str, width: i32, height: i32) -> u64 {
        let (hwnd, _, _) = create_window_record(
            state,
            CreateWindowRequest {
                class_identifier: WindowClassIdentifier::Name(class.to_owned()),
                title: String::new(),
                style: WS_CHILD,
                extended_style: 0,
                parent_handle: 0,
                menu_handle: 0,
                instance_handle: 0,
                x: 0,
                y: 0,
                width,
                height,
            },
            true,
        )
        .expect("create window record");
        assert_ne!(hwnd, 0, "create_window_record must allocate a handle");
        hwnd
    }

    /// Seed MoveWindow's register args (rcx..r9) and stack args (nHeight at
    /// rsp+0x28, bRepaint at rsp+0x30 — the Win64 ABI's 5th/6th slots).
    fn write_move_window_args(
        cpu: &mut IcedCpu,
        handle: u64,
        x: u64,
        y: u64,
        width: u64,
        height: u64,
        repaint: u64,
    ) {
        cpu.write_rcx(handle).ok();
        cpu.write_rdx(x).ok();
        cpu.write_r8(y).ok();
        cpu.write_r9(width).ok();
        cpu.write_rsp(STACK_TOP).ok();
        cpu.mem_write(STACK_TOP + 0x28, &height.to_le_bytes())
            .expect("write MoveWindow height");
        cpu.mem_write(STACK_TOP + 0x30, &repaint.to_le_bytes())
            .expect("write MoveWindow repaint");
    }

    /// Drive `handle_move_window` end to end and return its return value.
    /// `args` is `(handle, x, y, width, height, repaint)`.
    fn run_move_window(
        engine: &mut IcedCpu,
        state: &mut WinApiState,
        args: (u64, u64, u64, u64, u64, u64),
    ) -> u64 {
        let (handle, x, y, width, height, repaint) = args;
        write_move_window_args(engine, handle, x, y, width, height, repaint);
        handle_move_window(&mut HandlerContext::new(engine, test_environment(), state))
            .expect("MoveWindow handler")
            .return_value
    }

    /// Seed `CreateWindowExA`'s register + stack args (the Win64 ABI: four
    /// register args, then x/y/width/height/hWndParent/hMenu/hInstance/
    /// lpParam in the first eight stack slots). An unresolved class atom
    /// yields a window with NO guest WndProc, so the handler completes
    /// synchronously (returns the HWND without a WM_CREATE bridge).
    fn write_create_window_ex_args(
        cpu: &mut IcedCpu,
        parent: u64,
        style: u64,
    ) -> Result<(), &'static str> {
        cpu.write_rcx(0).map_err(|_| "ex_style")?;
        cpu.write_rdx(5).map_err(|_| "class atom")?;
        cpu.write_r8(0).map_err(|_| "title")?;
        cpu.write_r9(style).map_err(|_| "style")?;
        cpu.write_rsp(STACK_TOP).map_err(|_| "rsp")?;
        for (offset, value) in [
            (0x28, 10_u64),  // X
            (0x30, 20_u64),  // Y
            (0x38, 200_u64), // nWidth
            (0x40, 100_u64), // nHeight
            (0x48, parent),  // hWndParent
            (0x50, 0_u64),   // hMenu
            (0x58, 0_u64),   // hInstance
            (0x60, 0_u64),   // lpParam
        ] {
            cpu.mem_write(STACK_TOP + offset, &value.to_le_bytes())
                .map_err(|_| "stack arg")?;
        }
        Ok(())
    }

    /// Create a window through the real `CreateWindowExA` handler (not the
    /// bare `create_window_record`) so the host-visible window-set and
    /// z-order registrations run. Returns the new HWND.
    fn create_window_via_handler(
        engine: &mut IcedCpu,
        state: &mut WinApiState,
        parent: u64,
    ) -> u64 {
        let style = if parent == 0 {
            0
        } else {
            u64::from(crate::user32::WS_CHILD)
        };
        write_create_window_ex_args(engine, parent, style).expect("write CreateWindowExA args");
        handle_create_window_ex_a(&mut HandlerContext::new(engine, test_environment(), state))
            .expect("CreateWindowExA handler")
            .return_value
    }

    /// Seed `SetWindowPos`'s register + stack args (rcx=hwnd, rdx=insertAfter,
    /// r8=X, r9=Y, then cx/cy/uFlags in the first three stack slots).
    fn write_set_window_pos_rect(
        cpu: &mut IcedCpu,
        hwnd: u64,
        insert_after: u64,
        rect: (u64, u64, u64, u64),
        flags: u32,
    ) {
        let (x, y, cx, cy) = rect;
        cpu.write_rcx(hwnd).ok();
        cpu.write_rdx(insert_after).ok();
        cpu.write_r8(x).ok();
        cpu.write_r9(y).ok();
        cpu.write_rsp(STACK_TOP).ok();
        for (offset, value) in [(0x28, cx), (0x30, cy), (0x38, u64::from(flags))] {
            cpu.mem_write(STACK_TOP + offset, &value.to_le_bytes())
                .expect("write SetWindowPos stack arg");
        }
    }

    /// Drive `SetWindowPos` end to end with an explicit rect and return its
    /// return value.
    fn run_set_window_pos_at(
        engine: &mut IcedCpu,
        state: &mut WinApiState,
        hwnd: u64,
        insert_after: u64,
        rect: (u64, u64, u64, u64),
        flags: u32,
    ) -> u64 {
        write_set_window_pos_rect(engine, hwnd, insert_after, rect, flags);
        handle_set_window_pos(&mut HandlerContext::new(engine, test_environment(), state))
            .expect("SetWindowPos handler")
            .return_value
    }

    /// Drive `SetWindowPos` end to end and return its return value (the z-order
    /// tests' fixed 0, 0, 200, 100 rect).
    fn run_set_window_pos(
        engine: &mut IcedCpu,
        state: &mut WinApiState,
        hwnd: u64,
        insert_after: u64,
        flags: u32,
    ) -> u64 {
        run_set_window_pos_at(engine, state, hwnd, insert_after, (0, 0, 200, 100), flags)
    }

    /// The current guest z-order (back-to-front) as raw u64s.
    fn z_order(state: &mut WinApiState) -> Vec<u64> {
        state
            .present()
            .z_order
            .iter()
            .map(|hwnd| hwnd.as_u64())
            .collect()
    }

    fn record(state: &WinApiState, hwnd: u64) -> &crate::WindowRecord {
        state
            .try_window_state()
            .expect("window state initialised")
            .windows
            .iter()
            .find(|window| window.handle == crate::handles::Hwnd::from(hwnd))
            .expect("window record exists")
    }

    /// COLOR_INFOBK is the tooltip background — pinned so a future edit
    /// to the system-color table cannot silently drop the fidelity fix.
    #[test]
    fn sys_color_infobk_is_tooltip_yellow() {
        assert_eq!(sys_color(COLOR_INFOBK), 0x00ff_ffe1);
    }

    /// A WIE window has no non-client area, so AdjustWindowRect(Ex) must hand
    /// the client rect back unchanged (with or without a menu): the window
    /// created from it then has exactly the client size the app paints.
    #[test]
    fn adjust_window_rect_leaves_the_client_rect_unchanged() {
        let mut engine = test_engine();
        let mut state = test_state();
        for (has_menu, extended) in [(0, false), (1, false), (0, true), (1, true)] {
            for (offset, value) in [(0, 10), (4, 20), (8, 110), (12, 220)] {
                crate::user32::write_guest_i32(&mut engine, RECT_BUF + offset, value).unwrap();
            }
            engine.write_rcx(RECT_BUF).ok();
            engine.write_rdx(0x00CF_0000).ok(); // WS_OVERLAPPEDWINDOW
            engine.write_r8(has_menu).ok();
            engine.write_r9(0).ok();
            let mut ctx = HandlerContext::new(&mut engine, test_environment(), &mut state);
            let result = if extended {
                super::handle_adjust_window_rect_ex(&mut ctx)
            } else {
                handle_adjust_window_rect(&mut ctx)
            }
            .expect("AdjustWindowRect handler")
            .return_value;
            assert_eq!(result, 1, "a valid rect returns TRUE");
            for (offset, value) in [(0, 10), (4, 20), (8, 110), (12, 220)] {
                assert_eq!(read_i32(&mut engine, RECT_BUF + offset).unwrap(), value);
            }
        }
    }

    /// RNotepad's WM_SIZE handler calls MoveWindow on its multiline EDIT; the
    /// record must track the new geometry so GetClientRect and the paint row
    /// math follow the real size (pre-fix the record kept its creation size).
    #[test]
    fn move_window_updates_real_child_window_record() {
        let mut engine = test_engine();
        let mut state = test_state();
        let hwnd = push_child_window(&mut state, "MoveWindowChild", 64, 32);

        let move_result = run_move_window(&mut engine, &mut state, (hwnd, 0, 0, 320, 480, 1));

        assert_eq!(move_result, 1, "MoveWindow on a known window returns TRUE");
        let window = record(&state, hwnd);
        assert_eq!((window.x, window.y), (0, 0));
        assert_eq!((window.width, window.height), (320, 480));
        assert_eq!(window.client_rect, (0, 0, 320, 480));

        // The paint path sizes the client from the record:
        assert_eq!(window_client_size(&mut state, hwnd), (320, 480));
        // bRepaint = TRUE leaves the window invalidated — the paint cycle
        // repaints it at the new geometry (the status-bar-toggle regression:
        // a cleared flag left the moved EDIT's old pixels until a click).
        assert!(
            record(&state, hwnd).invalidated,
            "MoveWindow(…, TRUE) must invalidate the moved window"
        );

        // GetClientRect reports the moved size (the reported symptom).
        engine.write_rcx(hwnd).ok();
        engine.write_rdx(RECT_BUF).ok();
        engine.write_rsp(STACK_TOP).ok();
        let get_client_rect_ret = handle_get_client_rect(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("GetClientRect handler")
        .return_value;
        assert_eq!(get_client_rect_ret, 1);
        let left = read_i32(&mut engine, RECT_BUF).expect("RECT.left");
        let top = read_i32(&mut engine, RECT_BUF + 4).expect("RECT.top");
        let right = read_i32(&mut engine, RECT_BUF + 8).expect("RECT.right");
        let bottom = read_i32(&mut engine, RECT_BUF + 12).expect("RECT.bottom");
        assert_eq!((left, top, right, bottom), (0, 0, 320, 480));
    }

    /// MoveWindow returns nonzero for a known window and 0 for an unknown
    /// handle (real Windows returns 0 only when the window does not exist).
    #[test]
    fn move_window_returns_true_for_known_window_and_zero_for_unknown() {
        let mut engine = test_engine();
        let mut state = test_state();
        let hwnd = push_child_window(&mut state, "MoveWindowReturn", 100, 100);

        assert_eq!(
            run_move_window(&mut engine, &mut state, (hwnd, 0, 0, 200, 150, 1)),
            1
        );
        assert_eq!(
            run_move_window(
                &mut engine,
                &mut state,
                (0x0000_0011_2200_0000, 0, 0, 200, 150, 1)
            ),
            0
        );
    }

    /// bRepaint = TRUE clears a pending invalidation (a redraw was requested,
    /// so nothing stays pending); bRepaint = FALSE leaves it in place.
    #[test]
    fn move_window_repaint_flag_invalidates_the_window() {
        let mut engine = test_engine();
        let mut state = test_state();
        let hwnd = push_child_window(&mut state, "MoveWindowRepaint", 10, 10);
        find_window_mut(&mut state, hwnd)
            .expect("window record")
            .invalidate();

        // bRepaint = FALSE: the pending paint stands.
        run_move_window(&mut engine, &mut state, (hwnd, 0, 0, 100, 100, 0));
        assert!(
            record(&state, hwnd).invalidated,
            "no repaint keeps the pending invalidation"
        );

        // bRepaint = TRUE: the requested redraw leaves the window
        // invalidated — the paint cycle repaints it at its new geometry
        // (pre-fix the flag was CLEARED, so a moved control never repainted
        // until an unrelated event; the status-bar-toggle regression).
        run_move_window(&mut engine, &mut state, (hwnd, 0, 0, 100, 100, 1));
        assert!(
            record(&state, hwnd).invalidated,
            "repaint (TRUE) must leave the window invalidated for the paint cycle"
        );
    }

    /// MoveWindow carries no visibility state: unlike SetWindowPlacement
    /// (which derives `visible` from showCmd), it must not flip the record's
    /// visibility.
    #[test]
    fn move_window_does_not_change_visibility() {
        let mut engine = test_engine();
        let mut state = test_state();
        let hidden = push_child_window(&mut state, "HiddenChild", 10, 10);

        run_move_window(&mut engine, &mut state, (hidden, 0, 0, 50, 50, 1));

        assert!(
            !record(&state, hidden).visible,
            "a hidden window stays hidden after MoveWindow"
        );
    }

    /// Regression probe for the reported symptom: a multiline EDIT grown to
    /// 480 px tall (MoveWindow from the parent's WM_SIZE) fits several rows.
    /// Uses the same `layout_visible_lines` row math the control paint path
    /// applies to the record's client size.
    #[test]
    fn move_window_grown_multiline_edit_fits_multiple_rows() {
        let mut engine = test_engine();
        let mut state = test_state();
        // Notepad's pattern: an EDIT child created small, then sized by
        // MoveWindow from the WM_SIZE handler.
        let edit = push_child_window(&mut state, EDIT_CLASS, 64, 32);
        let move_result = run_move_window(&mut engine, &mut state, (edit, 0, 0, 320, 480, 1));
        assert_eq!(move_result, 1);

        let window = record(&state, edit);
        assert_eq!((window.width, window.height), (320, 480));
        assert!(
            window.control_kind.is_some(),
            "the Edit class resolves to a built-in control"
        );
        let width = window.width;
        let height = window.height;

        // The control paint path lays rows out at client width minus the 2 px
        // side margins, then clips rows to the client height (edit.rs).
        let rows = controls::layout_visible_lines(
            "alpha\nbeta\ngamma\ndelta\nepsilon",
            width.saturating_sub(4),
            16,
            0,
            true,
            0,
            &mut |_ch| 8,
        );
        let visible = rows.iter().filter(|row| row.y < height).count();
        assert!(
            visible >= 5,
            "5 lines at 16 px each fit a 480 px edit; saw {visible}"
        );
    }

    /// The legacy FAKE_WINDOW_HANDLE path drives the single-window WindowState
    /// geometry fields (the host winit window) and returns TRUE.
    #[test]
    fn move_window_fake_handle_updates_window_state() {
        let mut engine = test_engine();
        let mut state = test_state();

        let move_result = run_move_window(
            &mut engine,
            &mut state,
            (FAKE_WINDOW_HANDLE, 10, 20, 640, 480, 1),
        );

        assert_eq!(move_result, 1, "MoveWindow on the fake window returns TRUE");
        let window = state.window_state();
        assert_eq!(
            (
                window.window_x,
                window.window_y,
                window.window_width,
                window.window_height,
            ),
            (10, 20, 640, 480)
        );
    }

    /// The reconcile-on-change latch, create side: creating a top-level
    /// (parentless) window through the real handler bumps the window-set
    /// revision and stacks it at the TOP of the z-order; a CHILD window
    /// (parented) must not — it composites into its parent's surface and
    /// owns no host window.
    #[test]
    fn create_window_ex_top_level_bumps_rev_and_z_order() {
        let mut engine = test_engine();
        let mut state = test_state();
        let set_rev_before = state.present().windows_rev;

        let main = create_window_via_handler(&mut engine, &mut state, 0);
        assert_ne!(main, 0, "CreateWindowExA returns a handle");
        let rev_after_main = state.present().windows_rev;
        assert_eq!(
            rev_after_main,
            set_rev_before + 1,
            "a top-level create must bump the window-set revision"
        );

        let second = create_window_via_handler(&mut engine, &mut state, 0);
        assert_eq!(
            state.present().windows_rev,
            rev_after_main + 1,
            "each top-level create bumps the revision"
        );

        // A child of the second top-level: no host window, no revision.
        let child = create_window_via_handler(&mut engine, &mut state, second);
        assert_ne!(child, 0);
        assert_eq!(
            state.present().windows_rev,
            rev_after_main + 1,
            "a CHILD create must not bump the window-set revision"
        );

        // Z-order: creation order, newest topmost.
        assert_eq!(
            z_order(&mut state),
            vec![main, second],
            "the z-order tracks top-level creation order, back-to-front"
        );
    }

    /// The reconcile-on-change latch, destroy side: DestroyWindow of a
    /// top-level unregisters it (the host drops the stale winit window on
    /// the wake) and bumps the window-set revision; a child destroy leaves
    /// the set untouched.
    #[test]
    fn destroy_window_top_level_unregisters_and_bumps_rev() {
        let mut engine = test_engine();
        let mut state = test_state();
        let main = create_window_via_handler(&mut engine, &mut state, 0);
        let second = create_window_via_handler(&mut engine, &mut state, 0);
        let set_rev_before = state.present().windows_rev;

        // Destroy the topmost (second) window through the handler.
        engine.write_rcx(second).ok();
        engine.write_rsp(STACK_TOP).ok();
        let destroy_result = handle_destroy_window(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("DestroyWindow handler")
        .return_value;
        assert_eq!(
            destroy_result, 1,
            "DestroyWindow of a known window returns TRUE"
        );

        assert_eq!(
            state.present().windows_rev,
            set_rev_before + 1,
            "a top-level destroy must bump the window-set revision"
        );
        assert_eq!(
            z_order(&mut state),
            vec![main],
            "the destroyed top-level leaves the z-order"
        );

        // Destroy a CHILD: the window set is untouched (children own no
        // host window), so the revision must not move.
        let child = create_window_via_handler(&mut engine, &mut state, main);
        let set_rev_after_child = state.present().windows_rev;
        engine.write_rcx(child).ok();
        engine.write_rsp(STACK_TOP).ok();
        handle_destroy_window(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("DestroyWindow of a child");
        assert_eq!(
            state.present().windows_rev,
            set_rev_after_child,
            "a child destroy never changes the top-level set"
        );
    }

    /// Avalonia keeps whether a window is shown from `WM_SHOWWINDOW`, and hides
    /// a menu again at its next resize when the message never came.
    #[test]
    fn a_shown_and_a_placed_window_hear_about_it() {
        use super::super::callback_follow_up;
        use crate::user32::wm::WinMsg;
        let mut engine = test_engine();
        let mut state = test_state();
        let hwnd = create_window_via_handler(&mut engine, &mut state, 0);
        find_window_mut(&mut state, hwnd)
            .expect("window")
            .window_proc = 0x1234;

        let placed = crate::OuterReturn::MovedThenShow {
            window_handle: hwnd,
            command: 1,
        };
        let shown = callback_follow_up(&mut state, &mut engine, placed, 0)
            .expect("follow-up")
            .expect("a placed window is shown next");
        assert_eq!(shown.message, WinMsg::WM_SHOWWINDOW.as_u32());
        assert_eq!(shown.word_parameter, 1);
        assert!(record(&state, hwnd).visible);
        let after = callback_follow_up(&mut state, &mut engine, shown.outer_return, 0);
        assert!(after.expect("follow-up").is_none(), "nothing else changed");

        let again = super::super::mgr::show_window(&mut state, &mut engine, hwnd, 1, 1);
        assert!(again.expect("show").is_none(), "it was already visible");

        let maximized = super::super::mgr::show_window(&mut state, &mut engine, hwnd, 3, 1);
        let maximized = maximized.expect("show").expect("the geometry changed");
        assert_ne!(maximized.message, WinMsg::WM_SHOWWINDOW.as_u32());

        let hidden = super::super::mgr::show_window(&mut state, &mut engine, hwnd, 0, 1);
        let hidden = hidden.expect("hide").expect("it was visible");
        assert_eq!(hidden.message, WinMsg::WM_SHOWWINDOW.as_u32());
        assert_eq!(hidden.word_parameter, 0);
    }

    /// Godot creates its editor with `WS_MAXIMIZE`, reads the size at once and
    /// asks for `SW_SHOWMAXIMIZED` later.
    #[test]
    fn a_window_created_with_the_maximized_style_starts_maximized() {
        use super::super::pos::{WS_MAXIMIZE, start_maximized};
        let mut engine = test_engine();
        let mut state = test_state();
        let hwnd = create_window_via_handler(&mut engine, &mut state, 0);
        let geometry = |state: &WinApiState| {
            let window = record(state, hwnd);
            (window.x, window.y, window.width, window.height)
        };
        let asked = geometry(&state);
        start_maximized(&mut state, hwnd);
        assert_eq!(geometry(&state), asked, "the style does not ask for it");

        find_window_mut(&mut state, hwnd).expect("window").style |=
            WS_MAXIMIZE | crate::user32::WS_CAPTION;
        start_maximized(&mut state, hwnd);
        let (left, top, right, bottom) = state.display.nearest_monitor((0, 0, 1, 1)).1.work;
        assert_eq!(geometry(&state), (left, top, right - left, bottom - top));

        let _ = super::super::mgr::show_window(&mut state, &mut engine, hwnd, 9, 1).expect("show");
        assert_eq!(geometry(&state), asked, "SW_RESTORE goes back");

        let _ = super::super::mgr::show_window(&mut state, &mut engine, hwnd, 3, 1).expect("show");
        assert_eq!(geometry(&state), (left, top, right - left, bottom - top));
        let pending = &state.window_state().host_geometry_requests;
        assert!(pending.is_empty(), "the move it undoes is not sent");
    }

    /// Without `WS_CHILD`, `hWndParent` names the owner: the window is a
    /// top-level one, and it goes away with its owner.
    #[test]
    fn an_owned_window_is_top_level_and_dies_with_its_owner() {
        let mut engine = test_engine();
        let mut state = test_state();
        let main = create_window_via_handler(&mut engine, &mut state, 0);
        write_create_window_ex_args(&mut engine, main, 0).expect("write CreateWindowExA args");
        let owned = handle_create_window_ex_a(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("CreateWindowExA handler")
        .return_value;

        assert_eq!(record(&state, owned).parent_handle.as_u64(), 0);
        assert_eq!(z_order(&mut state), vec![main, owned]);

        // Hiding the active window hands the activation to its owner.
        for hwnd in [main, owned] {
            super::super::mgr::show_window(&mut state, &mut engine, hwnd, 1, 0).expect("show");
        }
        state.window_state().active_window_handle = owned.into();
        super::super::mgr::show_window(&mut state, &mut engine, owned, 0, 0).expect("hide");
        assert_eq!(state.window_state().active_window_handle, main.into());

        engine.write_rcx(main).ok();
        engine.write_rsp(STACK_TOP).ok();
        handle_destroy_window(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("DestroyWindow handler");
        assert_eq!(z_order(&mut state), Vec::<u64>::new());
        assert!(super::find_window(&mut state, owned).is_none());
    }

    /// The z-order testable core: `SetWindowPos` HWND_TOP / HWND_BOTTOM
    /// reorder the guest's top-level list (the host presenter mirrors it),
    /// while SWP_NOZORDER leaves it alone. The revision bumps only on a real
    /// z-change.
    #[test]
    fn set_window_pos_reorders_the_guest_z_order() {
        let mut engine = test_engine();
        let mut state = test_state();
        let first = create_window_via_handler(&mut engine, &mut state, 0);
        let second = create_window_via_handler(&mut engine, &mut state, 0);
        let third = create_window_via_handler(&mut engine, &mut state, 0);
        assert_eq!(z_order(&mut state), vec![first, second, third]);
        let z_rev_before = state.present().z_rev;

        // HWND_TOP (0): bring the backmost window to the front.
        assert_eq!(
            run_set_window_pos(&mut engine, &mut state, first, 0, 0),
            1,
            "SetWindowPos returns TRUE"
        );
        assert_eq!(
            z_order(&mut state),
            vec![second, third, first],
            "HWND_TOP moves the window to the top of the z-order"
        );
        assert_eq!(
            state.present().z_rev,
            z_rev_before + 1,
            "a real z-change bumps the z-order revision"
        );

        // HWND_BOTTOM (1): send the topmost window to the back.
        run_set_window_pos(&mut engine, &mut state, first, 1, 0);
        assert_eq!(
            z_order(&mut state),
            vec![first, second, third],
            "HWND_BOTTOM moves the window to the back of the z-order"
        );

        // SWP_NOZORDER (0x0004): the caller said "do not change z-order".
        let rev = state.present().z_rev;
        run_set_window_pos(&mut engine, &mut state, second, 0, 0x0004);
        assert_eq!(
            z_order(&mut state),
            vec![first, second, third],
            "SWP_NOZORDER leaves the z-order untouched"
        );
        assert_eq!(
            state.present().z_rev,
            rev,
            "a no-zorder SetWindowPos must not bump the revision"
        );

        // HWND_TOPMOST (-1) maps to top, and HWND_NOTOPMOST (-2) leaves an
        // ordinary window alone (topmost style is not tracked).
        run_set_window_pos(&mut engine, &mut state, third, 0xFFFF_FFFF_FFFF_FFFF, 0);
        assert_eq!(
            z_order(&mut state),
            vec![first, second, third],
            "HWND_TOPMOST reads as top"
        );
        run_set_window_pos(&mut engine, &mut state, third, 0xFFFF_FFFF_FFFF_FFFE, 0);
        assert_eq!(
            z_order(&mut state),
            vec![first, second, third],
            "HWND_NOTOPMOST does not send a window to the back"
        );
    }

    /// `SetWindowPos` applies the geometry part of the request to the window
    /// record. This is the comctl32 `TaskDialogIndirect` layout path: the
    /// dialog and its controls are created at 0x0 and then positioned with
    /// `SetWindowPos`, so ignoring x/y/cx/cy left every control at 0x0 (blank).
    #[test]
    fn set_window_pos_resizes_and_moves_the_window_record() {
        let mut engine = test_engine();
        let mut state = test_state();
        let hwnd = push_child_window(&mut state, "SetWindowPosChild", 100, 100);

        assert_eq!(
            run_set_window_pos_at(&mut engine, &mut state, hwnd, 0, (20, 30, 200, 50), 0),
            1,
            "SetWindowPos on a known window returns TRUE"
        );

        let window = record(&state, hwnd);
        assert_eq!((window.x, window.y), (20, 30), "x/y move onto the record");
        assert_eq!(
            (window.width, window.height),
            (200, 50),
            "cx/cy land on the record"
        );
        assert_eq!(
            window.client_rect,
            (0, 0, 200, 50),
            "the client rect tracks the new size"
        );
        assert!(
            window.invalidated,
            "a resized window is invalidated for the paint cycle"
        );
        assert!(
            window
                .flags
                .contains(crate::state::WindowFlags::ERASE_BACKGROUND),
            "a resize erases the class-brush background first"
        );
        assert_eq!(
            window_client_size(&mut state, hwnd),
            (200, 50),
            "the paint path sizes the client from the record"
        );
    }

    /// `SWP_NOSIZE` / `SWP_NOMOVE` keep the component they name and apply the
    /// other one.
    #[test]
    fn set_window_pos_honors_nosize_and_nomove() {
        let mut engine = test_engine();
        let mut state = test_state();
        let hwnd = push_child_window(&mut state, "SetWindowPosFlags", 100, 100);

        // SWP_NOSIZE (0x0001): the size arguments are ignored.
        run_set_window_pos_at(&mut engine, &mut state, hwnd, 0, (20, 30, 999, 888), 0x0001);
        let window = record(&state, hwnd);
        assert_eq!(
            (window.x, window.y),
            (20, 30),
            "SWP_NOSIZE still applies the move"
        );
        assert_eq!(
            (window.width, window.height),
            (100, 100),
            "SWP_NOSIZE keeps the current size"
        );

        // SWP_NOMOVE (0x0002): the position arguments are ignored.
        run_set_window_pos_at(
            &mut engine,
            &mut state,
            hwnd,
            0,
            (999, 888, 200, 50),
            0x0002,
        );
        let window = record(&state, hwnd);
        assert_eq!(
            (window.x, window.y),
            (20, 30),
            "SWP_NOMOVE keeps the current position"
        );
        assert_eq!(
            (window.width, window.height),
            (200, 50),
            "SWP_NOMOVE still applies the resize"
        );
    }

    /// `SWP_SHOWWINDOW` / `SWP_HIDEWINDOW` are the visibility inputs: a child
    /// created without `WS_VISIBLE` starts hidden, and show/hide flip the
    /// record plus invalidate it for the paint cycle.
    #[test]
    fn set_window_pos_honors_the_show_and_hide_flags() {
        let mut engine = test_engine();
        let mut state = test_state();
        let hwnd = push_child_window(&mut state, "SetWindowPosVisible", 100, 100);
        assert!(
            !record(&state, hwnd).visible,
            "a WS_CHILD record without WS_VISIBLE starts hidden"
        );

        // SWP_SHOWWINDOW (0x0040).
        run_set_window_pos_at(&mut engine, &mut state, hwnd, 0, (0, 0, 100, 100), 0x0040);
        let window = record(&state, hwnd);
        assert!(window.visible, "SWP_SHOWWINDOW shows the window");
        assert!(
            window.invalidated
                && window
                    .flags
                    .contains(crate::state::WindowFlags::ERASE_BACKGROUND),
            "showing invalidates with erase (mirrors ShowWindow)"
        );

        // SWP_HIDEWINDOW (0x0080).
        run_set_window_pos_at(&mut engine, &mut state, hwnd, 0, (0, 0, 100, 100), 0x0080);
        assert!(
            !record(&state, hwnd).visible,
            "SWP_HIDEWINDOW hides the window"
        );
    }

    /// `SWP_NOREDRAW` (0x0008) suppresses the invalidation a geometry change
    /// asks for, while the geometry itself still lands on the record.
    #[test]
    fn set_window_pos_noredraw_skips_the_invalidation() {
        let mut engine = test_engine();
        let mut state = test_state();
        let hwnd = push_child_window(&mut state, "SetWindowPosNoRedraw", 100, 100);

        run_set_window_pos_at(&mut engine, &mut state, hwnd, 0, (0, 0, 320, 240), 0x0008);

        let window = record(&state, hwnd);
        assert_eq!(
            (window.width, window.height),
            (320, 240),
            "SWP_NOREDRAW still applies the geometry"
        );
        assert!(
            !window.invalidated,
            "SWP_NOREDRAW suppresses the invalidation"
        );
    }

    /// A moved/resized TOP-LEVEL window forwards its new rect to the host
    /// presenter (the winit window follows); a CHILD composites into its
    /// parent's surface and owns no host window, so nothing is forwarded.
    #[test]
    fn set_window_pos_forwards_host_geometry_for_top_level_only() {
        let mut engine = test_engine();
        let mut state = test_state();
        let wake_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&wake_flag);
        state.present().wake = Some(std::sync::Arc::new(move || {
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        }));
        let top = create_window_via_handler(&mut engine, &mut state, 0);
        let child = create_window_via_handler(&mut engine, &mut state, top);

        // SWP_NOZORDER: the z-order stays out of it, geometry still applies.
        run_set_window_pos_at(&mut engine, &mut state, child, 0, (10, 20, 60, 20), 0x0004);
        assert_eq!(
            state.window_state().host_geometry_requests,
            [],
            "a child never moves a host window"
        );

        run_set_window_pos_at(
            &mut engine,
            &mut state,
            top,
            0,
            (100, 120, 400, 300),
            0x0004,
        );
        assert_eq!(
            state.window_state().host_geometry_requests,
            [(top, (100, 120, 400, 300))],
            "a top-level geometry change is forwarded to the host window"
        );
        assert!(
            wake_flag.load(std::sync::atomic::Ordering::SeqCst),
            "a forwarded move wakes the host presenter"
        );
    }

    /// An unknown handle fails the call and touches nothing (real Windows
    /// returns FALSE from `SetWindowPos` for a window it does not know).
    #[test]
    fn set_window_pos_unknown_handle_fails() {
        let mut engine = test_engine();
        let mut state = test_state();
        let hwnd = push_child_window(&mut state, "SetWindowPosUnknown", 100, 100);

        assert_eq!(
            run_set_window_pos_at(
                &mut engine,
                &mut state,
                0x0000_0011_2200_0000,
                0,
                (10, 20, 60, 20),
                0
            ),
            0,
            "an unknown handle must return FALSE"
        );
        let window = record(&state, hwnd);
        assert_eq!(
            (window.x, window.y, window.width, window.height),
            (0, 0, 100, 100),
            "the failed call leaves the known window untouched"
        );
    }

    /// `MoveWindow` forwards the new geometry of a TOP-LEVEL window to the host
    /// presenter (the same seam `SetWindowPlacement` / `SetWindowPos` use) and
    /// skips the forwarding for a child, which owns no host window.
    #[test]
    fn move_window_forwards_host_geometry_for_a_top_level_window() {
        let mut engine = test_engine();
        let mut state = test_state();
        let top = create_window_via_handler(&mut engine, &mut state, 0);
        let child = create_window_via_handler(&mut engine, &mut state, top);

        assert_eq!(
            run_move_window(&mut engine, &mut state, (child, 0, 0, 60, 20, 1)),
            1
        );
        assert_eq!(
            state.window_state().host_geometry_requests,
            [],
            "a child never moves a host window"
        );

        assert_eq!(
            run_move_window(&mut engine, &mut state, (top, 100, 120, 400, 300, 1)),
            1
        );
        assert_eq!(
            state.window_state().host_geometry_requests,
            [(top, (100, 120, 400, 300))],
            "a top-level move is forwarded to the host window"
        );

        // The same rect again: no host move for an unchanged geometry. The
        // pending request is cleared first (the runtime consumes it), so an
        // unchanged call is observable as "no new request".
        state.window_state().host_geometry_requests.clear();
        run_move_window(&mut engine, &mut state, (top, 100, 120, 400, 300, 1));
        assert_eq!(
            state.window_state().host_geometry_requests,
            [],
            "an unchanged rect must not move the host window again"
        );
    }

    /// What a test window record starts as: top-level, at the origin, 100x50,
    /// with a class no registration resolves (`create_window_record` then
    /// records no guest WndProc). Callers override the field under test.
    fn request(class: &str) -> CreateWindowRequest {
        CreateWindowRequest {
            class_identifier: WindowClassIdentifier::Name(class.to_owned()),
            title: String::new(),
            style: 0,
            extended_style: 0,
            parent_handle: 0,
            menu_handle: 0,
            instance_handle: 0,
            x: 0,
            y: 0,
            width: 100,
            height: 50,
        }
    }

    /// Create the record `request` describes and return its handle.
    fn push_window(state: &mut WinApiState, request: CreateWindowRequest) -> u64 {
        let (hwnd, _, _) =
            create_window_record(state, request, true).expect("create window record");
        assert_ne!(hwnd, 0, "create_window_record must allocate a handle");
        hwnd
    }

    /// The PID a guest compares against: `KERNEL32!GetCurrentProcessId`.
    fn current_process_id(engine: &mut IcedCpu, state: &mut WinApiState) -> u64 {
        crate::kernel32::handle_get_current_process_id(&mut HandlerContext::new(
            engine,
            test_environment(),
            state,
        ))
        .expect("GetCurrentProcessId handler")
        .return_value
    }

    /// Run `GetWindowThreadProcessId(hwnd, pid_va)` and return the tid.
    fn run_get_window_thread_process_id(
        engine: &mut IcedCpu,
        state: &mut WinApiState,
        hwnd: u64,
        pid_va: u64,
    ) -> u64 {
        engine.write_rcx(hwnd).ok();
        engine.write_rdx(pid_va).ok();
        handle_get_window_thread_process_id(&mut HandlerContext::new(
            engine,
            test_environment(),
            state,
        ))
        .expect("GetWindowThreadProcessId handler")
        .return_value
    }

    fn read_pid(engine: &mut IcedCpu, pid_va: u64) -> u32 {
        let mut bytes = [0_u8; 4];
        engine.mem_read(pid_va, &mut bytes).expect("read PID");
        u32::from_le_bytes(bytes)
    }

    /// Run `ClientToScreen(hwnd, &point)` and return its BOOL.
    fn run_client_to_screen(
        engine: &mut IcedCpu,
        state: &mut WinApiState,
        hwnd: u64,
        point_va: u64,
    ) -> u64 {
        engine.write_rcx(hwnd).ok();
        engine.write_rdx(point_va).ok();
        handle_client_to_screen(&mut HandlerContext::new(engine, test_environment(), state))
            .expect("ClientToScreen handler")
            .return_value
    }

    /// Run `ScreenToClient(hwnd, &point)` and return its BOOL.
    fn run_screen_to_client(
        engine: &mut IcedCpu,
        state: &mut WinApiState,
        hwnd: u64,
        point_va: u64,
    ) -> u64 {
        engine.write_rcx(hwnd).ok();
        engine.write_rdx(point_va).ok();
        handle_screen_to_client(&mut HandlerContext::new(engine, test_environment(), state))
            .expect("ScreenToClient handler")
            .return_value
    }

    fn write_point(engine: &mut IcedCpu, x: i32, y: i32) {
        engine
            .mem_write(POINT_BUF, &x.to_le_bytes())
            .expect("write POINT.x");
        engine
            .mem_write(POINT_BUF + 4, &y.to_le_bytes())
            .expect("write POINT.y");
    }

    fn read_point(engine: &mut IcedCpu) -> (i32, i32) {
        let mut x_bytes = [0_u8; 4];
        let mut y_bytes = [0_u8; 4];
        engine
            .mem_read(POINT_BUF, &mut x_bytes)
            .expect("read POINT.x");
        engine
            .mem_read(POINT_BUF + 4, &mut y_bytes)
            .expect("read POINT.y");
        (i32::from_le_bytes(x_bytes), i32::from_le_bytes(y_bytes))
    }

    /// Chromium's `WindowImpl::Init` asserts `pid == GetCurrentProcessId()`
    /// right after `CreateWindowExW`, and stores the tid for later
    /// `PostMessage` routing: a real window record must answer both.
    #[test]
    fn get_window_thread_process_id_matches_the_current_process_and_owner_thread() {
        let mut engine = test_engine();
        let mut state = test_state();
        let hwnd = push_window(&mut state, request("OwnerClass"));

        let expected_pid = current_process_id(&mut engine, &mut state);
        let owner_tid = u64::from(record(&state, hwnd).owner_tid);
        assert_ne!(owner_tid, 0, "the creating thread is recorded as owner");

        let tid = run_get_window_thread_process_id(&mut engine, &mut state, hwnd, PID_BUF);
        assert_eq!(tid, owner_tid, "the window reports its owner thread");
        assert_eq!(tid, u64::from(state.kernel.threads.current_tid()));

        assert_eq!(
            u64::from(read_pid(&mut engine, PID_BUF)),
            expected_pid & 0xffff_ffff,
            "the PID is the same one GetCurrentProcessId reports"
        );
    }

    /// The desktop window reports the running thread, an unknown handle
    /// reports nothing at all (tid 0, `*pid` untouched), and a NULL out-pointer
    /// is legal.
    #[test]
    fn get_window_thread_process_id_answers_the_desktop_and_no_unknown_window() {
        let mut engine = test_engine();
        let mut state = test_state();
        let expected_pid = current_process_id(&mut engine, &mut state);

        const SENTINEL: u32 = 0xAAAA_AAAA;
        engine
            .mem_write(PID_BUF, &SENTINEL.to_le_bytes())
            .expect("seed PID");

        assert_eq!(
            run_get_window_thread_process_id(&mut engine, &mut state, 0xDEAD_0000, PID_BUF),
            0,
            "an unknown handle has no thread"
        );
        assert_eq!(
            read_pid(&mut engine, PID_BUF),
            SENTINEL,
            "an unknown handle must not write *pid"
        );

        let tid = run_get_window_thread_process_id(
            &mut engine,
            &mut state,
            FAKE_DESKTOP_WINDOW_HANDLE,
            PID_BUF,
        );
        assert_eq!(tid, u64::from(state.kernel.threads.current_tid()));
        assert_eq!(
            u64::from(read_pid(&mut engine, PID_BUF)),
            expected_pid & 0xffff_ffff
        );

        assert_eq!(
            run_get_window_thread_process_id(
                &mut engine,
                &mut state,
                FAKE_DESKTOP_WINDOW_HANDLE,
                0
            ),
            tid,
            "a NULL pid out-pointer still answers the tid"
        );
    }

    /// A child's screen origin is the sum of every `(x, y)` on its
    /// `parent_handle` chain, so the two conversions are exact inverses.
    #[test]
    fn client_and_screen_coordinates_translate_through_the_parent_chain() {
        let mut engine = test_engine();
        let mut state = test_state();
        let parent = push_window(
            &mut state,
            CreateWindowRequest {
                x: 30,
                y: 40,
                ..request("ParentClass")
            },
        );
        let child = push_window(
            &mut state,
            CreateWindowRequest {
                style: WS_CHILD,
                parent_handle: parent,
                x: 5,
                y: 7,
                ..request("ChildClass")
            },
        );

        // Child client (1, 2) is screen (1+5+30, 2+7+40): both hops count.
        write_point(&mut engine, 1, 2);
        assert_eq!(
            run_client_to_screen(&mut engine, &mut state, child, POINT_BUF),
            1
        );
        assert_eq!(read_point(&mut engine), (36, 49));
        assert_eq!(
            run_screen_to_client(&mut engine, &mut state, child, POINT_BUF),
            1
        );
        assert_eq!(read_point(&mut engine), (1, 2));

        // A top-level window contributes only its own placement.
        write_point(&mut engine, 1, 2);
        assert_eq!(
            run_client_to_screen(&mut engine, &mut state, parent, POINT_BUF),
            1
        );
        assert_eq!(read_point(&mut engine), (31, 42));

        // An unknown handle fails and leaves the POINT alone.
        write_point(&mut engine, 1, 2);
        assert_eq!(
            run_client_to_screen(&mut engine, &mut state, 0xDEAD_0000, POINT_BUF),
            0
        );
        assert_eq!(read_point(&mut engine), (1, 2));

        // A NULL POINT fails.
        assert_eq!(run_screen_to_client(&mut engine, &mut state, child, 0), 0);

        // The legacy fake handle keeps translating through the host window's
        // own placement.
        {
            let window = state.window_state();
            window.window_x = 10;
            window.window_y = 20;
        }
        write_point(&mut engine, 1, 2);
        assert_eq!(
            run_client_to_screen(&mut engine, &mut state, FAKE_WINDOW_HANDLE, POINT_BUF),
            1
        );
        assert_eq!(read_point(&mut engine), (11, 22));
    }
}
