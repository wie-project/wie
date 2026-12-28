//! Window-manager state: show/enable/focus, invalidation, update, destroy, and
//! the focus-change delivery (split from the former `window.rs`).

use super::class::{find_window, find_window_mut, owner_of};
use super::pos::{SWP_FRAMECHANGED, apply_show_state, pos_changed};
use crate::OuterReturn;
use crate::present::peer_windows;
use crate::state::WindowFlags;
use crate::user32::wm::WinMsg;
use crate::user32::{
    FAKE_WINDOW_HANDLE, GWLP_WNDPROC_RAW, GuestCallbackRequest, HandlerContext, Result,
    WM_KILLFOCUS, WM_PAINT, WM_SETFOCUS, WS_DISABLED, WS_POPUP, WinApiControlSignal,
    WinApiHandlerResult, WinApiState, dispatch_control_proc, get_window_long_ptr_value,
    is_known_window,
};
use crate::win64_args::{ArgReg, read_arg};

const WM_ACTIVATE: u32 = WinMsg::WM_ACTIVATE.as_u32();
/// `WM_ACTIVATE` low word: deactivated / activated other than by a click.
pub(crate) const WA_INACTIVE: u64 = 0;
const WA_ACTIVE: u64 = 1;

/// Handles `USER32.dll!IsWindow`.
pub fn handle_is_window(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let window_handle = read_arg(engine, ArgReg::Rcx, "IsWindow")?;

    // Any runtime-known window is a valid window — including child controls,
    // not just the legacy fake top-level handle.
    // A handle is system-wide: another guest process may own it.
    let caller = state.process.process_id;
    let return_value = u64::from(
        is_known_window(state, window_handle)
            || peer_windows::foreign_owner(window_handle, caller).is_some(),
    );

    ctx.finish(return_value)
}
/// Handles `USER32.dll!IsWindowVisible`.
pub fn handle_is_window_visible(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let window_handle = read_arg(engine, ArgReg::Rcx, "IsWindowVisible")?;

    let return_value = u64::from(if window_handle == FAKE_WINDOW_HANDLE {
        state.window_state().window_visible
    } else {
        let windows = &state.window_state().windows;
        let hidden_child = crate::gdi32::is_hidden_child(windows, window_handle.into());
        match find_window(state, window_handle) {
            Some(window) => window.visible && !hidden_child,
            None => peer_windows::foreign_window(window_handle, state.process.process_id)
                .is_some_and(|window| window.visible),
        }
    });

    ctx.finish(return_value)
}
/// Handles `USER32.dll!IsWindowEnabled`.
pub fn handle_is_window_enabled(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let window_handle = read_arg(engine, ArgReg::Rcx, "IsWindowEnabled")?;

    let return_value = u64::from(if window_handle == FAKE_WINDOW_HANDLE {
        state.window_state().window_enabled
    } else {
        find_window(state, window_handle).is_some_and(|window| window.style & WS_DISABLED == 0)
    });

    ctx.finish(return_value)
}
/// Handles `USER32.dll!GetParent`.
pub fn handle_get_parent(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let window_handle = read_arg(engine, ArgReg::Rcx, "GetParent")?;

    // The owner counts as the parent of a popup, not of an overlapped window.
    let return_value = match find_window(state, window_handle) {
        Some(window) if window.parent_handle != crate::handles::Hwnd::NULL => {
            window.parent_handle.as_u64()
        }
        Some(window) if window.style & WS_POPUP != 0 => owner_of(state, window_handle),
        Some(_) => 0,
        None => {
            let caller = state.process.process_id;
            match peer_windows::foreign_window(window_handle, caller) {
                Some(window) if window.parent != crate::handles::Hwnd::NULL => {
                    window.parent.as_u64()
                }
                Some(window) if window.style & WS_POPUP != 0 => {
                    peer_windows::foreign_window_owner(window_handle, caller).unwrap_or(0)
                }
                _ => 0,
            }
        }
    };

    ctx.finish(return_value)
}
/// Handles `USER32.dll!SetParent` — reparent a window and answer its previous
/// parent.
///
/// Win64 ABI: `rcx` = `hwndChild`, `rdx` = `hwndNewParent`. The `HWND` a
/// caller gets back is the one it may need to restore, so it is the previous
/// `parent_handle` rather than a `BOOL`; an unknown child is NULL, which is
/// also the documented failure. Nothing else on the record changes: a child
/// keeps its own coordinates (Windows converts them, but this runtime's
/// `GetWindowRect` reports the stored origin, so converting here would make
/// the two disagree).
pub fn handle_set_parent(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let child_handle = read_arg(engine, ArgReg::Rcx, "SetParent")?;
    let new_parent_handle = read_arg(engine, ArgReg::Rdx, "SetParent")?;

    // A window cannot be inside of itself: every walk over the window tree relies
    // on that.
    let mut above = new_parent_handle;
    while let Some(window) = find_window(state, above) {
        if above == child_handle {
            const ERROR_INVALID_PARAMETER: u32 = 87;
            state.process.last_error = ERROR_INVALID_PARAMETER;
            return ctx.finish(0);
        }
        above = window.parent_handle.as_u64();
    }

    let Some(window) = find_window_mut(state, child_handle) else {
        // A window of another guest process: its owner keeps the record, and its
        // frames are shown in the new parent's top-level window from now on.
        let caller = state.process.process_id;
        let foreign = peer_windows::foreign_owner(child_handle, caller);
        let parent = crate::gdi32::resolve_window_ancestor(state, new_parent_handle);
        let (Some(_), Some(parent)) = (foreign, parent) else {
            return ctx.finish(0);
        };
        let present = state.present();
        let adopter = peer_windows::Adopter {
            window: parent.hwnd,
            channel: std::sync::Arc::clone(&present.channel),
            wake: present.wake.clone(),
        };
        peer_windows::adopt(child_handle, adopter);
        return ctx.finish(crate::user32::FAKE_DESKTOP_WINDOW_HANDLE);
    };
    let previous_parent = window.parent_handle.as_u64();
    window.parent_handle = crate::handles::Hwnd::from(new_parent_handle);

    ctx.finish(previous_parent)
}
/// Handles `USER32.dll!IsWindowUnicode` — TRUE for any window this runtime
/// knows, FALSE for anything else.
///
/// Every dispatch path here is width-agnostic: message payloads are converted
/// at the API boundary, not per window class, so a known window answers TRUE
/// whichever `RegisterClass`/`CreateWindowEx` variant created it.
pub fn handle_is_window_unicode(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let window_handle = read_arg(engine, ArgReg::Rcx, "IsWindowUnicode")?;

    let return_value = u64::from(is_known_window(state, window_handle));

    ctx.finish(return_value)
}
/// `GA_PARENT` / `GA_ROOT` / `GA_ROOTOWNER` (winuser.h).
const GA_PARENT: u64 = 1;
const GA_ROOT: u64 = 2;
const GA_ROOTOWNER: u64 = 3;

/// Handles `USER32.dll!GetAncestor`.
///
/// Win64 ABI: `rcx` = `hwnd`, `rdx` = `gaFlags`. `GA_PARENT` answers the direct
/// parent; `GA_ROOT` walks to the top of the parent chain, and `GA_ROOTOWNER`
/// goes on through the owners. An unknown window — or an undocumented flag — answers NULL, as on Windows.
pub fn handle_get_ancestor(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let window_handle = read_arg(engine, ArgReg::Rcx, "GetAncestor")?;
    let flags = read_arg(engine, ArgReg::Rdx, "GetAncestor")?;

    let Some(parent) =
        find_window(state, window_handle).map(|window| window.parent_handle.as_u64())
    else {
        return ctx.finish(0);
    };

    let ancestor = match flags {
        GA_PARENT => parent,
        GA_ROOT | GA_ROOTOWNER => {
            let mut top = window_handle;
            let mut current = parent;
            if current == 0 && flags == GA_ROOTOWNER {
                current = owner_of(state, top);
            }
            // Bounded walk: a corrupted parent cycle must not hang the host.
            for _ in 0..64 {
                if current == 0 || current == top {
                    break;
                }
                top = current;
                current =
                    find_window(state, current).map_or(0, |window| window.parent_handle.as_u64());
                if current == 0 && flags == GA_ROOTOWNER {
                    current = owner_of(state, top);
                }
            }
            top
        }
        _ => 0,
    };

    ctx.finish(ancestor)
}
/// Handles `USER32.dll!GetActiveWindow`.
pub fn handle_get_active_window(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let state = &mut *ctx.state;
    let return_value = state.window_state().active_window_handle.as_u64();

    ctx.finish(return_value)
}
/// Handles `USER32.dll!GetForegroundWindow`.
pub fn handle_get_foreground_window(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let state = &mut *ctx.state;
    let return_value = state.window_state().foreground_window_handle.as_u64();

    ctx.finish(return_value)
}
/// Handles `USER32.dll!ShowWindow`.
pub fn handle_show_window(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let window_handle = read_arg(engine, ArgReg::Rcx, "ShowWindow")?;

    let show_command = read_arg(engine, ArgReg::Rdx, "ShowWindow")?;

    let caller = state.process.process_id;
    if let Some(window) = peer_windows::foreign_window(window_handle, caller) {
        let _asked = super::pos::show_foreign_window(window_handle, caller, show_command);
        return ctx.finish(u64::from(window.visible));
    }

    let previously_visible = u64::from(match find_window(state, window_handle) {
        Some(window) => window.visible,
        None => state.window_state().window_visible,
    });
    if let Some(request) = show_window(
        state,
        engine,
        window_handle,
        show_command,
        previously_visible,
    )? {
        return Err(WinApiControlSignal::from(request).into());
    }

    ctx.finish(previously_visible)
}

/// Handles `USER32.dll!ShowOwnedPopups`: hides the windows `hWnd` owns, or shows
/// again those an earlier call hid.
pub fn handle_show_owned_popups(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let owner = read_arg(ctx.engine, ArgReg::Rcx, "ShowOwnedPopups")?;
    let show = read_arg(ctx.engine, ArgReg::Rdx, "ShowOwnedPopups")? & 0xffff_ffff != 0;
    let windows = &ctx.state.window_state().windows;
    let handles: Vec<u64> = windows.iter().map(|w| w.handle.as_u64()).collect();
    for popup in handles {
        if super::class::owner_of(ctx.state, popup) != owner {
            continue;
        }
        let Some(window) = super::class::find_window_mut(ctx.state, popup) else {
            continue;
        };
        if show == window.visible || (show && !window.flags.contains(WindowFlags::HIDDEN_BY_OWNER))
        {
            continue;
        }
        window.visible = show;
        if show {
            window.flags.remove(WindowFlags::HIDDEN_BY_OWNER);
            window.invalidate();
        } else {
            window.flags.insert(WindowFlags::HIDDEN_BY_OWNER);
        }
        crate::present::PresentState::request_paint(ctx.state, popup);
    }
    ctx.finish(1)
}

/// The `ShowWindow` body, shared with `DefWindowProc(WM_SYSCOMMAND)`. A change
/// of show state is announced to the guest: the returned callback carries it and
/// completes the calling API with `result`.
pub(crate) fn show_window(
    state: &mut WinApiState,
    engine: &mut dyn wie_cpu::CpuEngine,
    window_handle: u64,
    show_command: u64,
    result: u64,
) -> Result<Option<GuestCallbackRequest>> {
    tracing::debug!(
        target: "wiegui",
        hwnd = window_handle,
        show_command,
        "ShowWindow"
    );
    // The parent of a window this call hides while it was visible: its rect
    // vacates the owner surface, so the OWNER must erase over it (see below).
    let mut hidden_child_parent = None;
    let mut toggled = None;

    if window_handle == FAKE_WINDOW_HANDLE {
        // SW_HIDE is zero. Other commands make the window visible in the
        // current single-window model.
        state.window_state().window_visible = show_command != 0;
    } else if let Some(window) = find_window_mut(state, window_handle) {
        // Real window records track their own visibility (used by the host
        // mouse hit-test in `GuestHandle::window_at`).
        let was_visible = window.visible;
        if show_command == 0 && was_visible {
            hidden_child_parent = Some(window.parent_handle);
        }
        window.visible = show_command != 0;
        if window.visible != was_visible {
            toggled = Some((window.window_proc, window.unicode, window.owner_tid));
        }
        // Showing a window invalidates it with erase (real Windows): the
        // first paint cycle fills the client with the class-brush background
        // before the guest paints. Without this the owner surface stays
        // zeroed (black) until something else triggers an erase — a modal
        // dialog close, which then visibly "changes the background color".
        if show_command != 0 {
            window.invalidate();
            window.flags.insert(WindowFlags::ERASE_BACKGROUND);
        }
    }

    if show_command != 0 {
        // Showing a window is a visible change: bump the content revision so
        // the idle reconcile republishes its first painted frame (an unknown
        // window resolves to nothing and is a silent no-op).
        if toggled.is_some() {
            // What is inside was not drawn while this window was hidden.
            crate::user32::dialog::invalidate_subtree(state, window_handle.into());
        }
        crate::present::PresentState::request_paint(state, window_handle);
    } else if let Some(parent) = hidden_child_parent {
        // Hiding a visible CHILD vacates its rect in the owner surface —
        // real Windows repaints the parent's vacated region. Invalidate the
        // owner with erase and bump its revision, AND erase the owner
        // surface synchronously right now: the vacated rect is covered
        // without waiting for the paint synthesizer's cycle (the child is
        // hidden, so the WS_CLIPCHILDREN subtraction no longer excludes its
        // rect). The later synthesized erase is then a harmless repeat.
        if let Some(owner) = find_window_mut(state, parent.as_u64()) {
            owner.invalidate();
            owner.flags.insert(WindowFlags::ERASE_BACKGROUND);
        }
        crate::user32::message::erase_window_background(state, parent.as_u64());
        crate::present::PresentState::request_paint(state, parent.as_u64());
    }

    let state_changed = apply_show_state(state, window_handle, show_command);
    // The callback leaves without `finish`, whose mirror sync the host needs.
    state.sync_window_mirror();
    // A window of another thread cannot be called from this one.
    if let Some((callback_address, unicode, owner_tid)) = toggled
        && callback_address != 0
        && (owner_tid == 0 || owner_tid == state.kernel.threads.current_tid())
    {
        return Ok(Some(GuestCallbackRequest {
            callback_address,
            window_handle,
            message: WinMsg::WM_SHOWWINDOW.as_u32(),
            word_parameter: u64::from(show_command != 0),
            long_parameter: 0,
            unicode,
            outer_return: OuterReturn::Showing {
                window_handle,
                result,
                state_changed,
            },
        }));
    }
    shown(state, engine, window_handle, result, state_changed)
}

/// What a window that was just shown or hidden still brings, once it has seen
/// its `WM_SHOWWINDOW`: a hidden one passes the activation on, and one that
/// changed state learns its new geometry.
pub(super) fn shown(
    state: &mut WinApiState,
    engine: &mut dyn wie_cpu::CpuEngine,
    window_handle: u64,
    result: u64,
    state_changed: bool,
) -> Result<Option<GuestCallbackRequest>> {
    let hidden = find_window(state, window_handle).is_some_and(|window| !window.visible);
    if hidden && let Some(request) = super::destroy::activate_next_on_hide(state, window_handle) {
        state.sync_window_mirror();
        return Ok(Some(request));
    }
    if !state_changed {
        return Ok(None);
    }
    let outer_return = OuterReturn::Fixed(result);
    pos_changed(state, engine, window_handle, SWP_FRAMECHANGED, outer_return)
}

/// Handles `USER32.dll!EnableWindow`.
pub fn handle_enable_window(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let window_handle = read_arg(engine, ArgReg::Rcx, "EnableWindow")?;

    let enable_raw = read_arg(engine, ArgReg::Rdx, "EnableWindow")?;

    if window_handle == FAKE_WINDOW_HANDLE {
        let window_state = state.window_state();
        let previously_disabled = !window_state.window_enabled;
        window_state.window_enabled = enable_raw != 0;
        return ctx.finish(u64::from(previously_disabled));
    }
    let Some(window) = find_window_mut(state, window_handle) else {
        return ctx.finish(0);
    };
    // A `BOOL`: only the low half of the register means anything.
    let enable = enable_raw as u32 != 0;
    let previously_disabled = window.style & WS_DISABLED != 0;
    if enable == previously_disabled {
        window.style ^= WS_DISABLED;
        let (callback_address, unicode, owner_tid) =
            (window.window_proc, window.unicode, window.owner_tid);
        state.window_state().touch_window_mirror();
        // The callback leaves without `finish`, whose mirror sync the host needs.
        state.sync_window_mirror();
        if callback_address != 0
            && (owner_tid == 0 || owner_tid == state.kernel.threads.current_tid())
        {
            return Err(WinApiControlSignal::from(GuestCallbackRequest {
                callback_address,
                window_handle,
                message: WinMsg::WM_ENABLE.as_u32(),
                word_parameter: u64::from(enable),
                long_parameter: 0,
                unicode,
                outer_return: OuterReturn::Fixed(u64::from(previously_disabled)),
            })
            .into());
        }
        // A window of another thread cannot be called from this one.
        state.post_message(
            crate::handles::Hwnd::from(window_handle),
            WinMsg::WM_ENABLE.as_u32(),
            u64::from(enable),
            0,
        )?;
    }

    // EnableWindow returns nonzero when the window was previously disabled.
    ctx.finish(u64::from(previously_disabled))
}
/// Handles `USER32.dll!SetForegroundWindow`.
pub fn handle_set_foreground_window(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let window_handle = read_arg(engine, ArgReg::Rcx, "SetForegroundWindow")?;

    let caller = state.process.process_id;
    let success = activate_window(state, window_handle)?
        || super::pos::activate_foreign_window(window_handle, caller);

    ctx.finish(u64::from(success))
}

/// Make the top-level window of `window_handle` the active foreground window
/// and tell both windows. Returns whether the handle names a window.
///
/// The `WM_ACTIVATE` pair is posted rather than sent: the bridge carries one
/// guest callback per API stop. The keyboard focus follows when the new
/// window's `WM_ACTIVATE` reaches `DefWindowProc`, as on Windows. Chromium
/// drops every key until it has seen that message.
pub(super) fn activate_window(state: &mut WinApiState, window_handle: u64) -> Result<bool> {
    if !is_known_window(state, window_handle) {
        return Ok(false);
    }
    let mut target = crate::handles::Hwnd::from(window_handle);
    while let Some(window) = find_window(state, target.as_u64())
        && window.parent_handle != crate::handles::Hwnd::NULL
    {
        target = window.parent_handle;
    }
    let windows = state.window_state();
    let previous = windows.active_window_handle;
    windows.active_window_handle = target;
    windows.foreground_window_handle = target;
    if previous == target {
        return Ok(true);
    }
    if find_window(state, previous.as_u64()).is_some() {
        state.post_message(previous, WM_ACTIVATE, WA_INACTIVE, target.as_u64())?;
    }
    if find_window(state, target.as_u64()).is_some() {
        state.post_message(target, WM_ACTIVATE, WA_ACTIVE, previous.as_u64())?;
    }
    Ok(true)
}

/// `DefWindowProc`'s `WM_ACTIVATE`: an activated window takes the keyboard
/// focus, unless it or one of its children already has it. `focus` is the window
/// that gets it: the activated one, or a control of a dialog.
///
/// The active window is recorded here too, because the host window's own focus
/// changes arrive as this message without going through [`activate_window`].
pub(crate) fn default_activate(
    state: &mut WinApiState,
    engine: &mut dyn wie_cpu::CpuEngine,
    window_handle: u64,
    word_parameter: u64,
    focus: u64,
) -> Result<Option<WinApiControlSignal>> {
    let target = crate::handles::Hwnd::from(window_handle);
    if word_parameter & 0xffff == WA_INACTIVE {
        let windows = state.window_state();
        if windows.active_window_handle == target {
            windows.active_window_handle = crate::handles::Hwnd::NULL;
            windows.foreground_window_handle = crate::handles::Hwnd::NULL;
        }
        return Ok(None);
    }
    if find_window(state, window_handle).is_none() {
        return Ok(None);
    }
    let windows = state.window_state();
    windows.active_window_handle = target;
    windows.foreground_window_handle = target;
    let mut focused = windows.focus_window_handle;
    while focused != crate::handles::Hwnd::NULL {
        if focused == target {
            return Ok(None);
        }
        focused = find_window(state, focused.as_u64())
            .map_or(crate::handles::Hwnd::NULL, |window| window.parent_handle);
    }
    move_focus(state, engine, focus, OuterReturn::Fixed(0))
}
/// Handles `USER32.dll!SetActiveWindow`.
pub fn handle_set_active_window(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let window_handle = read_arg(engine, ArgReg::Rcx, "SetActiveWindow")?;

    let previous_window = state.window_state().active_window_handle;

    if window_handle == 0 {
        state.window_state().active_window_handle = crate::handles::Hwnd::NULL;
    } else if !activate_window(state, window_handle)? {
        return ctx.finish(0);
    }

    ctx.finish(previous_window.as_u64())
}
/// Handles `USER32.dll!SetFocus`.
pub fn handle_set_focus(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let window_handle = read_arg(engine, ArgReg::Rcx, "SetFocus")?;

    let previous_window = state.window_state().focus_window_handle;
    let accepted = window_handle == 0 || is_known_window(state, window_handle);

    if accepted
        && let Some(signal) = move_focus(
            state,
            engine,
            window_handle,
            OuterReturn::Fixed(previous_window.as_u64()),
        )?
    {
        return Err(signal.into());
    }

    ctx.finish(previous_window.as_u64())
}

/// Give `window_handle` the keyboard focus and deliver the focus messages.
/// `Some` is the bridge signal the caller has to return.
fn move_focus(
    state: &mut WinApiState,
    engine: &mut dyn wie_cpu::CpuEngine,
    window_handle: u64,
    outer_return: OuterReturn,
) -> Result<Option<WinApiControlSignal>> {
    let previous_window = state.window_state().focus_window_handle;
    state.window_state().focus_window_handle = crate::handles::Hwnd::from(window_handle);
    // The host reads focus from the presenter-side window mirror without
    // the big lock (the key handler must never wait behind guest work),
    // and the focus-change bridge below returns BEFORE `finish` — whose
    // rev-gated sync would otherwise wait for the next successful
    // dispatch. Rebuild the projection here so the mirror carries the
    // new focus the moment the handler returns.
    state.sync_window_mirror();

    // Windows sends WM_KILLFOCUS(old, new) then WM_SETFOCUS(new, old) when
    // the focus actually moves. Bridge synchronously (guest WndProcs) or
    // host-side (controls) — see deliver_focus_change.
    deliver_focus_change(
        state,
        engine,
        previous_window.as_u64(),
        window_handle,
        outer_return,
    )
}

/// Bridge one guest callback, or post it when the bridge is already taken.
///
/// The bridge is one-shot per API stop: the first callback returns as
/// `GuestCallbackRequested`; a later one is posted so it arrives after the
/// bridged message (queue order).
fn bridge_or_post(
    state: &mut WinApiState,
    bridged: &mut Option<WinApiControlSignal>,
    request: GuestCallbackRequest,
) -> Result<()> {
    if bridged.is_none() {
        *bridged = Some(WinApiControlSignal::GuestCallbackRequested { request });
        return Ok(());
    }
    // Queued behind the bridged message: route to the window's owning thread.
    state.post_message(
        crate::handles::Hwnd::from(request.window_handle),
        request.message,
        request.word_parameter,
        request.long_parameter,
    )
}

/// Deliver the focus-change message pair (`WM_KILLFOCUS` to `old_focus`, then
/// `WM_SETFOCUS` to `new_focus`) when the focus actually moved.
///
/// Control targets (host-side WndProc) are dispatched directly; a target with
/// a guest WndProc or dialog proc must be bridged through the
/// `GuestCallbackRequested` mechanism. The bridge is one-shot per API stop, so
/// at most one of the two is bridged — the other is dispatched host-side or
/// posted to the guest's queue (correct order, delivered before any input).
///
/// Returns the bridge signal when one is required (the caller returns it as
/// `Err(..)`); `Ok(None)` means both were delivered and the caller completes
/// normally.
pub(crate) fn deliver_focus_change(
    state: &mut WinApiState,
    engine: &mut dyn wie_cpu::CpuEngine,
    old_focus: u64,
    new_focus: u64,
    outer_return: OuterReturn,
) -> Result<Option<WinApiControlSignal>> {
    if old_focus == new_focus {
        return Ok(None);
    }

    // WM_KILLFOCUS first (Windows order), then WM_SETFOCUS. KILLFOCUS gets the
    // bridge slot when it needs one; a guest-WndProc SETFOCUS is then queued.
    let mut bridged = None;
    for (hwnd, message, wparam) in [
        (old_focus, WM_KILLFOCUS, new_focus),
        (new_focus, WM_SETFOCUS, old_focus),
    ] {
        if hwnd == 0 || !is_known_window(state, hwnd) {
            continue;
        }
        let (window_proc, dialog_proc, dialog_unicode, unicode, is_control) = state
            .window_state()
            .windows
            .iter()
            .find(|w| w.handle == crate::handles::Hwnd::from(hwnd))
            .map_or((0, 0, false, false, false), |w| {
                (
                    w.window_proc,
                    w.dialog_proc,
                    w.dialog_unicode,
                    w.unicode,
                    w.control_kind.is_some(),
                )
            });
        if is_control {
            // A guest-subclassed control (GWLP_WNDPROC replaced by the guest)
            // must see the focus message through its subclass proc, exactly
            // like a guest WndProc window — the subclass forwards it through
            // CallWindowProcW back into the host default. Plain controls
            // update their focus state host-side.
            let subclass =
                get_window_long_ptr_value(hwnd, GWLP_WNDPROC_RAW, state, "deliver_focus_change")?;
            if subclass == 0 {
                let _ = dispatch_control_proc(engine, state, hwnd, message, wparam, 0)?;
                continue;
            }
            let request = GuestCallbackRequest {
                callback_address: subclass,
                window_handle: hwnd,
                message,
                word_parameter: wparam,
                long_parameter: 0,
                unicode,
                outer_return,
            };
            bridge_or_post(state, &mut bridged, request)?;
            continue;
        }
        if window_proc == 0 && dialog_proc == 0 {
            continue;
        }
        let callback_address = if window_proc != 0 {
            window_proc
        } else {
            dialog_proc
        };
        let callback_unicode = if window_proc != 0 {
            unicode
        } else {
            dialog_unicode
        };
        let request = GuestCallbackRequest {
            callback_address,
            window_handle: hwnd,
            message,
            word_parameter: wparam,
            long_parameter: 0,
            unicode: callback_unicode,
            outer_return,
        };
        bridge_or_post(state, &mut bridged, request)?;
    }
    Ok(bridged)
}
/// Handles `USER32.dll!GetFocus`.
pub fn handle_get_focus(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let state = &mut *ctx.state;
    let return_value = state.window_state().focus_window_handle.as_u64();

    // whether it believes the window owns the keyboard.
    ctx.finish(return_value)
}
/// Handles `USER32.dll!UpdateWindow`.
pub fn handle_update_window(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let window_handle = read_arg(engine, ArgReg::Rcx, "UpdateWindow")?;

    let (window_proc, unicode) = {
        let windows = &state.window_state().windows;
        windows
            .iter()
            .find(|window| window.handle == crate::handles::Hwnd::from(window_handle))
            .map_or((0, false), |window| (window.window_proc, window.unicode))
    };

    if let Some(window) = find_window_mut(state, window_handle)
        && window.invalidated
        // A control or a dialog paints host-side from the message loop: its
        // update region has to stay until then.
        && window_proc != 0
    {
        window.invalidated = false;
        window.flags.insert(WindowFlags::UPDATE_PENDING);

        // UpdateWindow paints synchronously: erase the background first when
        // the invalidation requested it and a class brush exists (the
        // message-loop path synthesizes WM_ERASEBKGND ahead of WM_PAINT; here
        // the erase runs inline, DefWindowProc semantics).
        if window.flags.contains(WindowFlags::ERASE_BACKGROUND) {
            crate::user32::message::erase_window_background(state, window_handle);
        }

        // Synchronous WM_PAINT: the runtime bridges into the guest WndProc
        // and completes UpdateWindow with a fixed TRUE once it returns.
        return Err(WinApiControlSignal::GuestCallbackRequested {
            request: GuestCallbackRequest {
                callback_address: window_proc,
                window_handle,
                message: WM_PAINT,
                word_parameter: 0,
                long_parameter: 0,
                unicode,
                outer_return: OuterReturn::Fixed(1),
            },
        }
        .into());
    }

    // No update region or no guest WndProc: succeed without painting.
    let return_value = 1;

    ctx.finish(return_value)
}
/// Handles `USER32.dll!InvalidateRect`.
pub fn handle_invalidate_rect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let window_handle = read_arg(engine, ArgReg::Rcx, "InvalidateRect")?;

    let erase_background = read_arg(engine, ArgReg::R8, "InvalidateRect")?;

    let success = window_handle == 0 || is_known_window(state, window_handle);

    if let Some(window) = find_window_mut(state, window_handle) {
        window.invalidate();
        // bErase: OR so a TRUE erase request survives a later FALSE invalidation
        // of a different region (the update region accumulates, matching Windows).
        if erase_background != 0 {
            window.flags.insert(WindowFlags::ERASE_BACKGROUND);
        }
    }

    // An explicit invalidation requests a visible change: bump the content
    // revision so the idle reconcile republishes the surface (an unknown
    // window resolves to nothing and is a silent no-op).
    crate::present::PresentState::request_paint(state, window_handle);

    let return_value = u64::from(success);

    ctx.finish(return_value)
}
/// `RDW_*`, the flags of `RedrawWindow`.
const RDW_INVALIDATE: u64 = 0x001;
const RDW_INTERNALPAINT: u64 = 0x002;
const RDW_ERASE: u64 = 0x004;
const RDW_VALIDATE: u64 = 0x008;
const RDW_ALLCHILDREN: u64 = 0x080;
const RDW_UPDATENOW: u64 = 0x100;

/// Handles `USER32.dll!RedrawWindow`.
pub fn handle_redraw_window(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let window_handle = read_arg(engine, ArgReg::Rcx, "RedrawWindow")?;

    // No partial regions are tracked: any update rect or region is the whole
    // client area.
    let flags = read_arg(engine, ArgReg::R9, "RedrawWindow")?;

    let success = window_handle == 0 || is_known_window(state, window_handle);

    if flags & (RDW_INVALIDATE | RDW_INTERNALPAINT) != 0 {
        if flags & RDW_ALLCHILDREN != 0 {
            crate::user32::dialog::invalidate_subtree(state, window_handle.into());
        } else if let Some(window) = find_window_mut(state, window_handle) {
            window.invalidate();
        }
        if flags & RDW_ERASE != 0
            && let Some(window) = find_window_mut(state, window_handle)
        {
            window.flags.insert(WindowFlags::ERASE_BACKGROUND);
        }
        // A requested redraw is a visible change: bump the content revision so
        // the idle reconcile republishes the surface (an unknown window resolves
        // to nothing and is a silent no-op).
        crate::present::PresentState::request_paint(state, window_handle);
    } else if flags & RDW_VALIDATE != 0
        && let Some(window) = find_window_mut(state, window_handle)
    {
        window.invalidated = false;
        window.flags.remove(WindowFlags::UPDATE_PENDING);
    }

    // Only the thread that owns the window can run its WndProc; another one's
    // request is answered by that thread's next message.
    let owner = find_window_mut(state, window_handle).map(|window| window.owner_tid);
    if flags & RDW_UPDATENOW != 0 && owner == Some(state.kernel.threads.current_tid()) {
        return handle_update_window(ctx);
    }

    let return_value = u64::from(success);

    ctx.finish(return_value)
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::{
        RDW_INVALIDATE, RDW_VALIDATE, handle_get_ancestor, handle_is_window_unicode,
        handle_redraw_window,
    };
    use crate::test_support::{test_engine, test_environment, test_state_with_bump_heap};
    use crate::{HandlerContext, WinApiHandlerResult, WinApiState, WindowRecord};
    use wie_cpu::{CpuEngine, IcedCpu};

    /// 0x100_0000 + 0x1_0000 - 0x100 (leave room for a dummy return address).
    const STACK_TOP: u64 = 0x100_FF00;
    /// A root → child → grandchild chain of fake HWNDs.
    const ROOT: u64 = 0x6610_0020;
    const CHILD: u64 = 0x6610_0021;
    const GRANDCHILD: u64 = 0x6610_0022;

    /// `GA_PARENT` / `GA_ROOT` / `GA_ROOTOWNER` as a guest spells them.
    const GA_PARENT: u64 = 1;
    const GA_ROOT: u64 = 2;
    const GA_ROOTOWNER: u64 = 3;

    fn push_window(state: &mut WinApiState, handle: u64, parent: u64) {
        state.window_state().windows.push(WindowRecord {
            handle: crate::handles::Hwnd::from(handle),
            parent_handle: crate::handles::Hwnd::from(parent),
            title: "window".to_owned(),
            ..Default::default()
        });
    }

    /// The root → child → grandchild fixture.
    fn test_state() -> WinApiState {
        let mut state = test_state_with_bump_heap();
        push_window(&mut state, ROOT, 0);
        push_window(&mut state, CHILD, ROOT);
        push_window(&mut state, GRANDCHILD, CHILD);
        state
    }

    #[test]
    fn redraw_window_marks_and_clears_the_update_region() {
        let mut engine = test_engine();
        let mut state = test_state();
        for (flags, expected) in [(RDW_INVALIDATE, true), (RDW_VALIDATE, false)] {
            engine.write_rcx(ROOT).expect("rcx");
            engine.write_rdx(0).expect("rdx");
            engine.write_r8(0).expect("r8");
            engine.write_r9(flags).expect("r9");
            engine.write_rsp(STACK_TOP).expect("rsp");
            let mut ctx = HandlerContext::new(&mut engine, test_environment(), &mut state);
            let result = handle_redraw_window(&mut ctx).expect("RedrawWindow");
            assert_eq!(result.return_value, 1);
            let window = super::find_window_mut(&mut state, ROOT).expect("the window");
            assert_eq!(window.invalidated, expected, "flags {flags:#x}");
        }
    }

    fn get_ancestor(engine: &mut IcedCpu, state: &mut WinApiState, hwnd: u64, flags: u64) -> u64 {
        engine.write_rcx(hwnd).expect("rcx");
        engine.write_rdx(flags).expect("rdx");
        engine.write_rsp(STACK_TOP).expect("rsp");
        let result: WinApiHandlerResult =
            handle_get_ancestor(&mut HandlerContext::new(engine, test_environment(), state))
                .expect("GetAncestor handler should succeed");
        result.return_value
    }

    #[test]
    fn get_ancestor_walks_the_parent_chain() {
        let mut engine = test_engine();
        let mut state = test_state();
        assert_eq!(
            get_ancestor(&mut engine, &mut state, GRANDCHILD, GA_PARENT),
            CHILD,
            "GA_PARENT is the direct parent"
        );
        assert_eq!(
            get_ancestor(&mut engine, &mut state, GRANDCHILD, GA_ROOT),
            ROOT,
            "GA_ROOT skips every intermediate parent"
        );
        assert_eq!(
            get_ancestor(&mut engine, &mut state, GRANDCHILD, GA_ROOTOWNER),
            ROOT,
            "the owner link is the same field here"
        );
    }

    #[test]
    fn get_ancestor_of_a_root_is_itself() {
        let mut engine = test_engine();
        let mut state = test_state();
        assert_eq!(get_ancestor(&mut engine, &mut state, ROOT, GA_ROOT), ROOT);
        assert_eq!(get_ancestor(&mut engine, &mut state, ROOT, GA_PARENT), 0);
    }

    #[test]
    fn get_ancestor_answers_null_for_unknown_windows_and_flags() {
        let mut engine = test_engine();
        let mut state = test_state();
        assert_eq!(
            get_ancestor(&mut engine, &mut state, 0xDEAD_BEEF, GA_ROOT),
            0
        );
        assert_eq!(get_ancestor(&mut engine, &mut state, GRANDCHILD, 4), 0);
    }

    #[test]
    fn is_window_unicode_answers_for_known_windows_only() {
        let mut engine = test_engine();
        let mut state = test_state();
        for hwnd in [ROOT, CHILD, GRANDCHILD] {
            engine.write_rcx(hwnd).expect("rcx");
            engine.write_rsp(STACK_TOP).expect("rsp");
            let result: WinApiHandlerResult = handle_is_window_unicode(&mut HandlerContext::new(
                &mut engine,
                test_environment(),
                &mut state,
            ))
            .expect("IsWindowUnicode handler should succeed");
            assert_eq!(result.return_value, 1, "hwnd {hwnd:#x} is a known window");
        }

        engine.write_rcx(0xDEAD_BEEF).expect("rcx");
        let unknown = handle_is_window_unicode(&mut HandlerContext::new(
            &mut engine,
            test_environment(),
            &mut state,
        ))
        .expect("IsWindowUnicode handler should succeed")
        .return_value;
        assert_eq!(unknown, 0, "an unknown handle answers FALSE");
    }
}
