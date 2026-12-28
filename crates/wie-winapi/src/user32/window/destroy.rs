//! `DestroyWindow`: the message sequence and the removal of the records.
//!
//! Windows sends `WM_DESTROY` to the window and then down its child tree, frees
//! the children bottom-up with `WM_NCDESTROY`, and ends with the window's own
//! `WM_NCDESTROY`. That last message is where a guest lets go of the object
//! behind the window (Chromium's `OnFinalMessage`, MFC's `PostNcDestroy`), so
//! without it an application never learns that its window is gone.

use super::class::{find_window, owner_of};
use crate::OuterReturn;
use crate::capability::PresentAccess;
use crate::handles::Hwnd;
use crate::user32::wm::WinMsg;
use crate::user32::{
    GuestCallbackRequest, HandlerContext, Result, WinApiHandlerResult, WinApiState,
};
use crate::win64_args::{ArgReg, read_arg};

/// One step of a running destruction, or of the activation change of a hide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DestroyStep {
    /// Send this message to the window.
    Send(u64, u32),
    /// Send the first window `WM_ACTIVATE`; the second is the other one of the
    /// change.
    Activate(u64, u64, bool),
    /// Every message was delivered: drop the record.
    Remove(u64),
}

/// A `DestroyWindow` in progress, last step first.
#[derive(Debug)]
pub(crate) struct Destruction {
    root: u64,
    steps: Vec<DestroyStep>,
}

/// The windows that go away with `parent`: its children and the windows it owns.
fn children(state: &mut WinApiState, parent: u64) -> Vec<u64> {
    let others: Vec<(u64, Hwnd)> = state
        .window_state()
        .windows
        .iter()
        .filter(|window| window.handle != Hwnd::from(parent))
        .map(|window| (window.handle.as_u64(), window.parent_handle))
        .collect();
    others
        .into_iter()
        .filter(|(window, of)| *of == Hwnd::from(parent) || owner_of(state, *window) == parent)
        .map(|(window, _)| window)
        .collect()
}

fn push_destroy(state: &mut WinApiState, window: u64, steps: &mut Vec<DestroyStep>) {
    steps.push(DestroyStep::Send(window, WinMsg::WM_DESTROY.as_u32()));
    for child in children(state, window) {
        push_destroy(state, child, steps);
    }
}

fn push_free(state: &mut WinApiState, window: u64, steps: &mut Vec<DestroyStep>) {
    for child in children(state, window) {
        push_free(state, child, steps);
    }
    steps.push(DestroyStep::Send(window, WinMsg::WM_NCDESTROY.as_u32()));
    steps.push(DestroyStep::Remove(window));
}

/// Handles `USER32.dll!DestroyWindow`.
pub fn handle_destroy_window(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let window_handle = read_arg(&mut *ctx.engine, ArgReg::Rcx, "DestroyWindow")?;
    let state = &mut *ctx.state;
    if find_window(state, window_handle).is_none() {
        return ctx.finish(0);
    }
    // Called again from the window's own `WM_DESTROY` / `WM_NCDESTROY`.
    if state
        .window_state()
        .destructions
        .iter()
        .any(|running| running.root == window_handle)
    {
        return ctx.finish(1);
    }

    let mut steps = activate_next(state, window_handle);
    clear_focus_slots(state, window_handle);
    tracing::debug!(target: "wiegui", hwnd = window_handle, "DestroyWindow");

    push_destroy(state, window_handle, &mut steps);
    push_free(state, window_handle, &mut steps);
    // A destroyed top-level publishes no frame, so the presenter would never
    // wake to drop its host window: request the sync, and bump the window-set
    // revision it reconciles on. Owned windows have a host window too; children
    // live inside their parent's surface.
    for step in &steps {
        let DestroyStep::Remove(window) = *step else {
            continue;
        };
        if find_window(state, window).is_some_and(|record| record.parent_handle == Hwnd::NULL) {
            state.unregister_top_level(Hwnd::from(window));
            state.request_host_sync();
        }
    }
    steps.reverse();
    state.window_state().destructions.push(Destruction {
        root: window_handle,
        steps,
    });
    match next_destroy_message(state, window_handle) {
        Some(request) => Err(crate::WinApiControlSignal::GuestCallbackRequested { request }.into()),
        None => ctx.finish(1),
    }
}

/// `leaving` is about to be hidden or destroyed. If it is the active window,
/// Windows activates its owner, or else the topmost window left. Without that
/// Qt has no focus window once a menu closed, and drops every key.
fn activate_next(state: &mut WinApiState, leaving: u64) -> Vec<DestroyStep> {
    let old = Hwnd::from(leaving);
    if state.window_state().active_window_handle != old {
        return Vec::new();
    }
    let mut candidates = state.present().z_order.clone();
    candidates.push(Hwnd::from(owner_of(state, leaving)));
    let Some(next) = candidates.into_iter().rev().find(|&window| {
        window != old && find_window(state, window.as_u64()).is_some_and(|w| w.visible)
    }) else {
        return Vec::new();
    };
    let windows = state.window_state();
    windows.active_window_handle = next;
    windows.foreground_window_handle = next;
    vec![
        DestroyStep::Activate(leaving, next.as_u64(), false),
        DestroyStep::Activate(next.as_u64(), leaving, true),
    ]
}

/// The activation change `ShowWindow(SW_HIDE)` sends before it returns: Qt
/// crashes when it comes after the window is gone.
pub(super) fn activate_next_on_hide(
    state: &mut WinApiState,
    hidden: u64,
) -> Option<GuestCallbackRequest> {
    let mut steps = activate_next(state, hidden);
    steps.reverse();
    // Not the handle itself: the guest may destroy the window meanwhile.
    let root = !hidden;
    state
        .window_state()
        .destructions
        .push(Destruction { root, steps });
    next_destroy_message(state, root)
}

/// The next message the destruction of `root` owes the guest, applying the
/// host-side steps before it. `None` when the window is gone.
pub(crate) fn next_destroy_message(
    state: &mut WinApiState,
    root: u64,
) -> Option<GuestCallbackRequest> {
    loop {
        let destructions = &mut state.window_state().destructions;
        let index = destructions
            .iter()
            .position(|running| running.root == root)?;
        let step = destructions
            .get_mut(index)
            .and_then(|running| running.steps.pop());
        let (window, message, word_parameter, long_parameter) = match step {
            None => {
                destructions.remove(index);
                return None;
            }
            Some(DestroyStep::Remove(window)) => {
                remove_window(state, window);
                continue;
            }
            Some(DestroyStep::Send(window, message)) => (window, message, 0, 0),
            Some(DestroyStep::Activate(window, other, active)) => {
                let message = WinMsg::WM_ACTIVATE.as_u32();
                (window, message, u64::from(active), other)
            }
        };
        let current_tid = state.kernel.threads.current_tid();
        // A guest may destroy a child itself from the parent's
        // `WM_DESTROY`, and a window of another thread cannot be called
        // from this one.
        let Some((callback_address, unicode)) = find_window(state, window)
            .filter(|record| record.owner_tid == 0 || record.owner_tid == current_tid)
            .map(|record| match record.window_proc {
                0 => (record.dialog_proc, record.dialog_unicode),
                window_proc => (window_proc, record.unicode),
            })
            .filter(|(callback_address, _)| *callback_address != 0)
        else {
            continue;
        };
        return Some(GuestCallbackRequest {
            callback_address,
            window_handle: window,
            message,
            word_parameter,
            long_parameter,
            unicode,
            outer_return: OuterReturn::Destroying(root),
        });
    }
}

/// The callback an outer API still owes once the current one returned `lresult`:
/// `WM_NCCALCSIZE` and `WM_CREATE` after `WM_NCCREATE`, the message a
/// `WM_NCCALCSIZE` or `WM_NCHITTEST` delayed, or the next `DestroyWindow` one.
pub fn callback_follow_up(
    state: &mut WinApiState,
    engine: &mut dyn wie_cpu::CpuEngine,
    outer_return: OuterReturn,
    lresult: u64,
) -> Result<Option<GuestCallbackRequest>> {
    match outer_return {
        OuterReturn::Destroying(root) => Ok(next_destroy_message(state, root)),
        OuterReturn::Showing {
            window_handle,
            result,
            state_changed,
        } => super::mgr::shown(state, engine, window_handle, result, state_changed),
        OuterReturn::MovedThenShow {
            window_handle,
            command,
        } => super::mgr::show_window(state, engine, window_handle, command, 1),
        OuterReturn::FileOk(dialog) => {
            crate::comdlg32::item_dialog::file_ok_answered(state, engine, dialog, lresult)
        }
        OuterReturn::DialogMessage {
            window_handle,
            message,
            word_parameter,
        } if lresult & 0xffff_ffff == 0 => crate::user32::dialog::default_message(
            state,
            engine,
            window_handle,
            message,
            word_parameter,
        ),
        OuterReturn::FrameQuery(rect_va) => super::frame::frame_answered(state, engine, rect_va),
        OuterReturn::TitlePress(window_handle) => {
            super::frame::title_pressed(state, window_handle);
            Ok(None)
        }
        OuterReturn::HitTest { .. } => Ok(super::frame::press_after_hit_test(
            state,
            outer_return,
            lresult,
        )),
        other => other
            .nc_create_follow_up(lresult)
            .map(|create| super::frame::ask_frame_first(state, engine, create, false))
            .transpose(),
    }
}

/// A dead handle must not stay the target of keys; the host window that gains
/// focus next activates its own.
fn clear_focus_slots(state: &mut WinApiState, window: u64) {
    let windows = state.window_state();
    for slot in [
        &mut windows.active_window_handle,
        &mut windows.foreground_window_handle,
        &mut windows.focus_window_handle,
    ] {
        if *slot == Hwnd::from(window) {
            *slot = Hwnd::NULL;
        }
    }
}

fn remove_window(state: &mut WinApiState, window: u64) {
    clear_focus_slots(state, window);
    crate::present::peer_windows::forget(window);
    crate::user32::menu::forget_system_menu(state, window);
    crate::user32::dialog::destroyed(state, window);
    state.present().forget_window(Hwnd::from(window));
    let windows = state.window_state();
    windows.control_states.remove(&Hwnd::from(window));
    windows
        .windows
        .retain(|record| record.handle != Hwnd::from(window));
    windows.touch_window_mirror();
}
