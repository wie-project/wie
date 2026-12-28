//! Window lifecycle: creation/destruction, text, focus, show/enable state, and
//! the class-name registry (split from the former `window.rs`).
//!
//! Geometry and system-metrics helpers live in [`geom`]; the geometry-changing
//! operations (`MoveWindow` move/resize, `SetWindowPos`
//! move/resize/visibility/z-order) in
//! [`geom_ops`]; window text/font helpers in [`text`]; `CreateWindowExA/W` in
//! [`create`]; the window-manager state (show/enable/focus/invalidation/
//! destroy) in [`mgr`]. Capture, the window/class long-pointer accessors and
//! the window-lookup helpers live in [`class`].

use super::{
    Context, HandlerContext, Result, WinApiHandlerResult, read_u32, with_typed_write,
    write_guest_ansi_c_string, write_guest_utf16_c_string,
};
use crate::guest_layout::{WinRect, WinWindowInfo};
use crate::win64_args::{ArgReg, read_arg};

pub(super) mod class;
mod create;
mod destroy;
mod frame;
mod geom;
mod geom_ops;
mod mgr;
mod pos;
mod text;

pub(crate) use class::{
    find_window, find_window_mut, handle_set_window_long_ptr_impl, owner_of, owner_to_be,
};
pub use class::{
    handle_get_capture, handle_get_class_long_ptr_a, handle_get_class_long_ptr_w,
    handle_get_window_long_ptr_a, handle_get_window_long_ptr_w, handle_release_capture,
    handle_set_capture, handle_set_class_long_ptr_a, handle_set_class_long_ptr_w,
    handle_set_window_long_ptr_a, handle_set_window_long_ptr_w,
};
pub use create::{handle_create_window_ex_a, handle_create_window_ex_w};
pub(crate) use destroy::Destruction;
pub use destroy::{callback_follow_up, handle_destroy_window};
pub(crate) use frame::{
    FrameQuery, HTCAPTION, HTCLIENT, begin_move, caption_double_click, default_calc_size,
    hit_test_press,
};
pub use geom::{
    handle_adjust_window_rect, handle_adjust_window_rect_ex, handle_client_to_screen,
    handle_get_client_rect, handle_get_desktop_window, handle_get_dlg_ctrl_id,
    handle_get_sys_color, handle_get_sys_color_brush, handle_get_window,
    handle_get_window_placement, handle_get_window_thread_process_id, handle_is_child,
    handle_is_iconic, handle_is_zoomed, handle_screen_to_client, handle_scroll_window_ex,
    handle_set_rect, handle_set_window_placement,
};
pub use geom_ops::{handle_defer_window_pos, handle_move_window, handle_set_window_pos};
pub use mgr::{
    handle_enable_window, handle_get_active_window, handle_get_ancestor, handle_get_focus,
    handle_get_foreground_window, handle_get_parent, handle_invalidate_rect, handle_is_window,
    handle_is_window_enabled, handle_is_window_unicode, handle_is_window_visible,
    handle_redraw_window, handle_set_active_window, handle_set_focus, handle_set_foreground_window,
    handle_set_parent, handle_show_owned_popups, handle_show_window, handle_update_window,
};
pub use text::{
    handle_get_window_text_a, handle_get_window_text_length_a, handle_get_window_text_length_w,
    handle_get_window_text_w, handle_set_window_text_a, handle_set_window_text_w,
};
// Test-only: the placement tests assert against the same 44-byte struct size
// the handlers write/validate. The lib build does not reference it through
// this path (geom.rs uses the const directly), so gate the re-export.
#[cfg(test)]
pub(crate) use geom::WINDOWPLACEMENT_LENGTH;
pub use geom::sys_colorref;
pub(crate) use geom::{sys_color, window_screen_origin};
pub(crate) use mgr::{WA_INACTIVE, default_activate, deliver_focus_change, show_window};
pub use pos::HOST_GEOMETRY_WPARAM;
pub(crate) use pos::{default_pos_changed, host_move, host_resize, peer_request, sys_command_show};
pub(crate) use text::{default_set_text, set_window_font, window_font};

/// Where a window is on the screen; `None` for a handle that is no window.
pub(crate) fn screen_rect(
    state: &mut crate::WinApiState,
    hwnd: u64,
) -> Option<crate::monitors::Rect> {
    let (width, height) = find_window(state, hwnd).map(|it| (it.width, it.height))?;
    let (x, y) = window_screen_origin(state, hwnd)?;
    Some(crate::monitors::rect_of(x, y, width, height))
}

/// Handles `USER32.dll!GetWindowRect`.
pub fn handle_get_window_rect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let window_handle = read_arg(engine, ArgReg::Rcx, "GetWindowRect")?;

    let rect_va = read_arg(engine, ArgReg::Rdx, "GetWindowRect")?;

    let caller = state.process.process_id;
    // On the screen, for a child window too.
    let rect = screen_rect(state, window_handle)
        .map(|(x, y, right, bottom)| (x, y, right.saturating_sub(x), bottom.saturating_sub(y)))
        .or_else(|| {
            crate::present::peer_windows::foreign_window(window_handle, caller)
                .map(|window| (window.x, window.y, window.width, window.height))
        });
    let success = rect.is_some() && rect_va != 0;

    if let Some((x, y, width, height)) = rect.filter(|_| rect_va != 0) {
        let right = x
            .checked_add(width)
            .context("GetWindowRect right coordinate overflow")?;

        let bottom = y
            .checked_add(height)
            .context("GetWindowRect bottom coordinate overflow")?;

        // One shared-lock borrow instead of four per-field writes; the RECT
        // layout + pinned offsets live in `crate::guest_layout::WinRect`.
        with_typed_write::<WinRect, _, _>(engine, rect_va, |rect| {
            rect.left = x;
            rect.top = y;
            rect.right = right;
            rect.bottom = bottom;
            Ok(())
        })
        .context("failed to write GetWindowRect RECT")?;
    }

    let return_value = u64::from(success);

    ctx.finish(return_value)
}
/// `sizeof(WINDOWINFO)` on Win64 — the `cbSize` a caller must pass.
const WINDOWINFO_LENGTH: u32 = core::mem::size_of::<WinWindowInfo>() as u32;

/// Handles `USER32.dll!GetWindowInfo` — fill a `WINDOWINFO` from the window
/// record.
///
/// `cbSize` must be `sizeof(WINDOWINFO)` (0x3C on Win64); anything else is a
/// caller bug Windows reports as FALSE, and faking a fill would leave the
/// guest reading fields the old ABI laid out elsewhere. `rcWindow`/`rcClient`
/// are in screen coordinates: the record's origin plus its (client) extent —
/// WIE does not render a separate non-client frame, so the two coincide except
/// for windows that track a distinct client size (dialogs and controls).
///
/// The border metrics report 0: there is no frame border to report in this
/// coordinate model, and Wine's common dialogs only use them to align a
/// preview against the client rect.
pub fn handle_get_window_info(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let window_handle = read_arg(engine, ArgReg::Rcx, "GetWindowInfo")?;
    let info_va = read_arg(engine, ArgReg::Rdx, "GetWindowInfo")?;
    if info_va == 0 {
        return ctx.finish(0);
    }
    // Copy the record out: the window borrow ends here, so the activation
    // read below can take the state again.
    let origin = window_screen_origin(state, window_handle);
    let (window_x, window_y) = origin.unwrap_or_default();
    let Some((handle, window_w, window_h, client_w, client_h, style, ex_style)) =
        find_window(state, window_handle).map(|window| {
            (
                window.handle,
                window.width,
                window.height,
                window.client_rect.2,
                window.client_rect.3,
                window.style,
                window.extended_style,
            )
        })
    else {
        return ctx.finish(0);
    };
    let cb_size = read_u32(engine, info_va).context("failed to read WINDOWINFO.cbSize")?;
    if cb_size != WINDOWINFO_LENGTH {
        return ctx.finish(0);
    }
    // WS_ACTIVECAPTION (winuser.h 0x0001): "the window is currently active".
    let active = state.window_state().active_window_handle == handle;

    with_typed_write::<WinWindowInfo, _, _>(engine, info_va, |info| {
        // The write zero-fills the struct; keep cbSize so a reused WINDOWINFO
        // passes the size check on the next call.
        info.cb_size = WINDOWINFO_LENGTH;
        info.rc_window = WinRect {
            left: window_x,
            top: window_y,
            right: window_x.saturating_add(window_w),
            bottom: window_y.saturating_add(window_h),
        };
        info.rc_client = WinRect {
            left: window_x,
            top: window_y,
            right: window_x.saturating_add(if client_w > 0 { client_w } else { window_w }),
            bottom: window_y.saturating_add(if client_h > 0 { client_h } else { window_h }),
        };
        info.style = style;
        info.ex_style = ex_style;
        info.window_status = u32::from(active);
        Ok(())
    })
    .context("failed to write WINDOWINFO")?;

    ctx.finish(1)
}
/// Handles dynamic `USER32.dll!GetDpiForWindow`.
pub fn handle_get_dpi_for_window(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let _window_handle = read_arg(engine, ArgReg::Rcx, "GetDpiForWindow")?;

    ctx.finish(u64::from(crate::dpi::dpi()))
}
/// Handles dynamic `USER32.dll!AdjustWindowRectExForDpi`.
pub fn handle_adjust_window_rect_ex_for_dpi(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let rect_va = read_arg(engine, ArgReg::Rcx, "AdjustWindowRectExForDpi")?;

    let _style = read_arg(engine, ArgReg::Rdx, "AdjustWindowRectExForDpi")?;

    let _has_menu = read_arg(engine, ArgReg::R8, "AdjustWindowRectExForDpi")?;

    let _extended_style = read_arg(engine, ArgReg::R9, "AdjustWindowRectExForDpi")?;

    // The fifth argument, dpi, is on the Win64 stack. For now the fake desktop
    // uses 96 DPI, so preserving the supplied client rectangle is sufficient.
    let return_value = u64::from(rect_va != 0);

    ctx.finish(return_value)
}

/// Handles `USER32.dll!GetClassNameA`.
pub fn handle_get_class_name_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_get_class_name(ctx, "GetClassNameA", false)
}

/// Handles `USER32.dll!GetClassNameW`.
pub fn handle_get_class_name_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_get_class_name(ctx, "GetClassNameW", true)
}

pub(crate) fn handle_get_class_name(
    ctx: &mut HandlerContext<'_>,
    api_name: &str,
    unicode: bool,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let window_handle = read_arg(engine, ArgReg::Rcx, api_name)?;

    let buffer_va = read_arg(engine, ArgReg::Rdx, api_name)?;

    let max_count = read_arg(engine, ArgReg::R8, api_name)?;

    let class_name = state
        .window_state()
        .windows
        .iter()
        .find(|window| window.handle == crate::handles::Hwnd::from(window_handle))
        .map_or(String::new(), |window| window.class_name.clone());

    let capacity = usize::try_from(max_count)
        .with_context(|| format!("{api_name} buffer capacity does not fit usize"))?;

    // GetClassName returns the character count copied (excluding the NUL), or
    // zero on failure — both writers already report that.
    let copied = if class_name.is_empty() {
        0
    } else if unicode {
        write_guest_utf16_c_string(engine, buffer_va, capacity, &class_name)
            .with_context(|| format!("failed to write class name for {api_name}"))?
    } else {
        write_guest_ansi_c_string(engine, buffer_va, capacity, &class_name)
            .with_context(|| format!("failed to write class name for {api_name}"))?
    };

    let return_value =
        u64::try_from(copied).with_context(|| format!("{api_name} length does not fit u64"))?;

    ctx.finish(return_value)
}
