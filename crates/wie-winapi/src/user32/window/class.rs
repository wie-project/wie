//! Capture/mouse tracking, the window/class long-pointer accessors, and the
//! window-lookup helpers (split from the former `window.rs`).

use crate::user32::{
    GWLP_HWNDPARENT, GWLP_WNDPROC, HandlerContext, Result, WS_CHILD, WS_POPUP, WinApiHandlerResult,
    WinApiState, WindowRecord, get_window_long_ptr_value, is_known_window,
    set_window_long_ptr_value, window_long_ptr_index,
};
use crate::win64_args::{ArgReg, read_arg};

/// Handles `USER32.dll!SetWindowLongPtrW`.
pub fn handle_set_window_long_ptr_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_set_window_long_ptr_impl(ctx, "SetWindowLongPtrW")
}

/// Handles `USER32.dll!SetWindowLongPtrA`.
pub fn handle_set_window_long_ptr_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_set_window_long_ptr_impl(ctx, "SetWindowLongPtrA")
}

/// Shared `SetWindowLongPtrA/W` implementation.
///
/// `GWLP_WNDPROC` additionally records the replaced value as the window's
/// `subclass_original_wndproc` (on the FIRST subclass) — for a built-in
/// control that is WIE's default-control-proc marker (0), which
/// `CallWindowProcW(hwnd, <marker>, …)` recognizes to run the host default
/// control dispatch when the guest subclass forwards a message it does not
/// handle (notepad's `EDIT_WndProc` pattern).
pub(crate) fn handle_set_window_long_ptr_impl(
    ctx: &mut HandlerContext<'_>,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let window_handle = read_arg(engine, ArgReg::Rcx, api_name)?;

    let index_raw = read_arg(engine, ArgReg::Rdx, api_name)?;

    let new_value = read_arg(engine, ArgReg::R8, api_name)?;

    let previous_value =
        set_window_long_ptr_value(window_handle, index_raw, new_value, state, api_name)?;

    remember_subclass_original(state, window_handle, index_raw, previous_value);

    ctx.finish(previous_value)
}

/// When a guest replaces `GWLP_WNDPROC`, remember the proc it displaced the
/// first time (see the handler doc above). Re-subclassing and restoring keep
/// the original class default unchanged. Only a built-in control has a default to
/// remember: a guest window's own procedure is called like any other.
fn remember_subclass_original(
    state: &mut WinApiState,
    window_handle: u64,
    index_raw: u64,
    previous_value: u64,
) {
    if window_long_ptr_index(index_raw, "SetWindowLongPtr").ok() != Some(GWLP_WNDPROC) {
        return;
    }
    if let Some(window) = find_window_mut(state, window_handle)
        && window.window_proc == 0
        && window.subclass_original_wndproc == 0
    {
        window.subclass_original_wndproc = previous_value;
    }
}

/// Handles `USER32.dll!SetCapture`.
pub fn handle_set_capture(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let window_handle = read_arg(engine, ArgReg::Rcx, "SetCapture")?;

    let previous_window = state.window_state().capture_window_handle;

    // SetCapture(NULL) releases; real windows (including child controls, whose
    // WndProc captures implicitly while pressed) become the capture owner.
    if window_handle == 0 || is_known_window(state, window_handle) {
        state.window_state().capture_window_handle = crate::handles::Hwnd::from(window_handle);
        state.window_state().touch_window_mirror();
    }

    ctx.finish(previous_window.as_u64())
}
/// Handles `USER32.dll!GetCapture`.
pub fn handle_get_capture(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let state = &mut *ctx.state;
    let return_value = state.window_state().capture_window_handle.as_u64();

    ctx.finish(return_value)
}
/// Handles `USER32.dll!ReleaseCapture`.
pub fn handle_release_capture(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let state = &mut *ctx.state;
    state.window_state().capture_window_handle = crate::handles::Hwnd::NULL;
    state.window_state().touch_window_mirror();

    let return_value = 1;

    ctx.finish(return_value)
}

/// Handles `USER32.dll!GetWindowLongPtrA`.
pub fn handle_get_window_long_ptr_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let window_handle = read_arg(engine, ArgReg::Rcx, "GetWindowLongPtrA")?;

    let index_raw = read_arg(engine, ArgReg::Rdx, "GetWindowLongPtrA")?;

    let value = get_window_long_ptr_value(window_handle, index_raw, state, "GetWindowLongPtrA")?;

    ctx.finish(value)
}
/// Handles `USER32.dll!GetWindowLongPtrW`.
pub fn handle_get_window_long_ptr_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let window_handle = read_arg(engine, ArgReg::Rcx, "GetWindowLongPtrW")?;

    let index_raw = read_arg(engine, ArgReg::Rdx, "GetWindowLongPtrW")?;

    let value = get_window_long_ptr_value(window_handle, index_raw, state, "GetWindowLongPtrW")?;

    ctx.finish(value)
}

pub(crate) fn find_window(state: &mut WinApiState, handle: u64) -> Option<&WindowRecord> {
    state
        .window_state()
        .windows
        .iter()
        .find(|window| window.handle == crate::handles::Hwnd::from(handle))
}

/// What a window that is not a child gets as its owner when it is created with
/// `requested` as its parent: the top-level window that one is in.
pub(crate) fn owner_to_be(state: &mut WinApiState, requested: u64) -> Option<u64> {
    let caller = state.process.process_id;
    crate::gdi32::resolve_window_ancestor(state, requested)
        .map(|ancestor| ancestor.hwnd.as_u64())
        // Another process's window: a game started inside its editor.
        .or_else(|| {
            crate::present::peer_windows::foreign_owner(requested, caller).map(|_| requested)
        })
}

/// The owner of a window that is not a child, or 0.
pub(crate) fn owner_of(state: &mut WinApiState, handle: u64) -> u64 {
    let Some((style, parent)) = find_window(state, handle).map(|w| (w.style, w.parent_handle))
    else {
        return 0;
    };
    if style & (WS_CHILD | WS_POPUP) == WS_CHILD {
        return 0;
    }
    match get_window_long_ptr_value(handle, GWLP_HWNDPARENT, state, "GetWindow") {
        Ok(owner) if owner != 0 => owner,
        _ => parent.as_u64(),
    }
}

pub(crate) fn find_window_mut(state: &mut WinApiState, handle: u64) -> Option<&mut WindowRecord> {
    // The mutate accessor: bump the mirror revision so the finish seam
    // rebuilds the presenter-side projection after whatever field writes the
    // caller performs through the returned record.
    state.window_state().touch_window_mirror();
    state
        .window_state()
        .windows
        .iter_mut()
        .find(|window| window.handle == crate::handles::Hwnd::from(handle))
}

/// Handles `USER32.dll!GetClassLongPtrA`.
pub fn handle_get_class_long_ptr_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_get_class_long_ptr_impl(ctx, "GetClassLongPtrA")
}

/// Handles `USER32.dll!GetClassLongPtrW`.
pub fn handle_get_class_long_ptr_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_get_class_long_ptr_impl(ctx, "GetClassLongPtrW")
}

fn handle_get_class_long_ptr_impl(
    ctx: &mut HandlerContext<'_>,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let window_handle = read_arg(engine, ArgReg::Rcx, api_name)?;

    let index_raw = read_arg(engine, ArgReg::Rdx, api_name)?;

    let atom = window_class_atom(state, window_handle);

    let return_value = if atom == 0 {
        0
    } else {
        let index = window_long_ptr_index(index_raw, api_name)?;
        state
            .window_state()
            .class_long_ptr_values
            .iter()
            .find(|(stored_atom, stored_index, _)| *stored_atom == atom && *stored_index == index)
            .map_or(0, |(_, _, value)| *value)
    };

    ctx.finish(return_value)
}

/// Handles `USER32.dll!SetClassLongPtrA`.
pub fn handle_set_class_long_ptr_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_set_class_long_ptr_impl(ctx, "SetClassLongPtrA")
}

/// Handles `USER32.dll!SetClassLongPtrW`.
pub fn handle_set_class_long_ptr_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_set_class_long_ptr_impl(ctx, "SetClassLongPtrW")
}

fn handle_set_class_long_ptr_impl(
    ctx: &mut HandlerContext<'_>,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let window_handle = read_arg(engine, ArgReg::Rcx, api_name)?;

    let index_raw = read_arg(engine, ArgReg::Rdx, api_name)?;

    let new_value = read_arg(engine, ArgReg::R8, api_name)?;

    let atom = window_class_atom(state, window_handle);

    let return_value = if atom == 0 {
        0
    } else {
        let index = window_long_ptr_index(index_raw, api_name)?;
        set_class_long_ptr_value(state, atom, index, new_value)
    };

    ctx.finish(return_value)
}

/// Resolve a window handle to its registered class atom (0 when unregistered).
fn window_class_atom(state: &mut WinApiState, window_handle: u64) -> u16 {
    state
        .window_state()
        .windows
        .iter()
        .find(|window| window.handle == crate::handles::Hwnd::from(window_handle))
        .map_or(0, |window| window.class_atom)
}

/// Store a class-long value; returns the previous value.
fn set_class_long_ptr_value(state: &mut WinApiState, atom: u16, index: i64, new_value: u64) -> u64 {
    let previous_value = state
        .window_state()
        .class_long_ptr_values
        .iter()
        .find(|(stored_atom, stored_index, _)| *stored_atom == atom && *stored_index == index)
        .map_or(0, |(_, _, value)| *value);

    if let Some(entry) = state
        .window_state()
        .class_long_ptr_values
        .iter_mut()
        .find(|(stored_atom, stored_index, _)| *stored_atom == atom && *stored_index == index)
    {
        entry.2 = new_value;
    } else {
        state
            .window_state()
            .class_long_ptr_values
            .push((atom, index, new_value));
    }

    previous_value
}
