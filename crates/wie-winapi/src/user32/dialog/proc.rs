//! The dialog-proc surface: `IsDialogMessageA/W` keyboard translation and
//! `DefDlgProcA/W`.
//!
//! `IsDialogMessageA/W` handles Tab / Shift+Tab focus movement across
//! `WS_TABSTOP` children and Enter / Esc → `WM_COMMAND(IDOK/IDCANCEL)` to
//! the dialog proc.

use crate::win64_args::{ArgReg, read_arg};
use anyhow::{Context, Result};

use crate::OuterReturn;
use crate::user32::{
    BN_CLICKED, BS_DEFPUSHBUTTON, BS_TYPEMASK, GuestCallbackRequest, HandlerContext, IDCANCEL,
    KEY_STATE_DOWN, VK_ESCAPE, VK_RETURN, VK_SHIFT, VK_TAB, WM_COMMAND, WM_KEYDOWN, WS_TABSTOP,
    WinApiControlSignal, WinApiHandlerResult, WinApiState, checked_address,
    controls::ControlClassKind, controls::ControlState, find_window, make_command_wparam,
    message::handle_default_window_procedure, read_u32, read_u64, window::deliver_focus_change,
};

/// Outcome of an `IsDialogMessage` keyboard translation.
enum DialogKeyAction {
    /// Not a dialog-navigation key — caller continues normal dispatch.
    None,
    /// Tab / Shift+Tab — host-side focus movement only.
    Focus,
    /// Enter — activate a push button (default or focused): bridge
    /// `WM_COMMAND(BN_CLICKED)` with the button's id to the dialog proc.
    ActivateButton(u64),
    /// Esc — bridge `WM_COMMAND(IDCANCEL)` to the dialog proc.
    Command(u64),
}

/// Handles `USER32.dll!IsDialogMessageA`.
pub fn handle_is_dialog_message_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_is_dialog_message_impl(ctx, "IsDialogMessageA")
}
/// Handles `USER32.dll!IsDialogMessageW`.
pub fn handle_is_dialog_message_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_is_dialog_message_impl(ctx, "IsDialogMessageW")
}

/// Shared `IsDialogMessageA/W` implementation.
fn handle_is_dialog_message_impl(
    ctx: &mut HandlerContext<'_>,
    api_name: &str,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let dialog_hwnd = read_arg(engine, ArgReg::Rcx, api_name)?;
    let message_address = read_arg(engine, ArgReg::Rdx, api_name)?;

    let (dialog_proc, dialog_unicode) = find_window(state, dialog_hwnd)
        .filter(|w| w.dialog_proc != 0)
        .map_or((0, false), |w| (w.dialog_proc, w.dialog_unicode));

    if dialog_proc == 0 || message_address == 0 {
        // Not a dialog (or no message): caller continues normal dispatch.
        return ctx.finish(0);
    }

    let message = read_u32(engine, checked_address(message_address, 8, "MSG.message"))
        .with_context(|| format!("failed to read MSG.message for {api_name}"))?;
    let word_parameter = read_u64(engine, checked_address(message_address, 16, "MSG.wParam"))
        .with_context(|| format!("failed to read MSG.wParam for {api_name}"))?;

    // Tab navigation is fully host-side; Enter/Esc become WM_COMMAND to the
    // dialog proc (bridged, so EndDialog inside the proc works). Enter
    // activates the focused push button, else the default one
    // (BS_DEFPUSHBUTTON); with neither it is not consumed.
    let action = match message {
        WM_KEYDOWN => match word_parameter & 0xFF {
            VK_TAB => DialogKeyAction::Focus,
            VK_RETURN => {
                let target = focused_dialog_button(state, dialog_hwnd)
                    .or_else(|| default_push_button(state, dialog_hwnd));
                target.map_or(DialogKeyAction::None, DialogKeyAction::ActivateButton)
            }
            VK_ESCAPE => DialogKeyAction::Command(IDCANCEL),
            _ => DialogKeyAction::None,
        },
        _ => DialogKeyAction::None,
    };

    // Host keyboard writes (set_key_state) reach the guest array here —
    // the Shift+Tab read below must see them.
    state.drain_key_writes();
    match action {
        DialogKeyAction::None => ctx.finish(0),
        DialogKeyAction::Focus => {
            tracing::debug!(
                target: "wiegui",
                hwnd = dialog_hwnd,
                "IsDialogMessage: Tab focus move"
            );
            if let Some(signal) =
                advance_dialog_focus(state, engine, dialog_hwnd, vk_is_shift_down(state))?
            {
                return Err(signal.into());
            }
            ctx.finish(1)
        }
        DialogKeyAction::ActivateButton(button_hwnd) => {
            tracing::debug!(
                target: "wiegui",
                hwnd = dialog_hwnd,
                button = button_hwnd,
                "IsDialogMessage: Enter activates button"
            );
            // The button's control id (stored in its menu_handle) is the
            // WM_COMMAND id the dialog proc sees — identical to a click.
            let id = find_window(state, button_hwnd).map_or(0, |w| w.menu_handle) & 0xFFFF;
            // Consumed: the caller's DispatchMessage must not see the message.
            // The guest dialog proc runs synchronously (WM_COMMAND may call
            // EndDialog), then IsDialogMessage completes with TRUE.
            Err(WinApiControlSignal::GuestCallbackRequested {
                request: GuestCallbackRequest {
                    callback_address: dialog_proc,
                    window_handle: dialog_hwnd,
                    message: WM_COMMAND,
                    word_parameter: make_command_wparam(id, BN_CLICKED),
                    long_parameter: 0,
                    unicode: dialog_unicode,
                    outer_return: OuterReturn::Fixed(1),
                },
            }
            .into())
        }
        DialogKeyAction::Command(id) => {
            tracing::debug!(
                target: "wiegui",
                hwnd = dialog_hwnd,
                id,
                "IsDialogMessage: Enter/Esc command"
            );
            // Consumed: the caller's DispatchMessage must not see the message.
            // The guest dialog proc runs synchronously (WM_COMMAND may call
            // EndDialog), then IsDialogMessage completes with TRUE.
            Err(WinApiControlSignal::GuestCallbackRequested {
                request: GuestCallbackRequest {
                    callback_address: dialog_proc,
                    window_handle: dialog_hwnd,
                    message: WM_COMMAND,
                    word_parameter: make_command_wparam(id, BN_CLICKED),
                    long_parameter: 0,
                    unicode: dialog_unicode,
                    outer_return: OuterReturn::Fixed(1),
                },
            }
            .into())
        }
    }
}

/// The control `(dialog, control, previous)` asks for among those `offered`
/// takes, going round at the ends.
fn next_item(
    ctx: &mut HandlerContext<'_>,
    offered: impl Fn(&[crate::WindowRecord], usize) -> std::ops::Range<usize>,
    wanted_style: u32,
) -> Result<WinApiHandlerResult> {
    let dialog = ctx.engine.read_rcx()?;
    let control = ctx.engine.read_rdx()?;
    let previous = ctx.engine.read_r8()? & 0xffff_ffff != 0;
    let windows = &ctx.state.window_state().windows;
    let children: Vec<crate::WindowRecord> = windows
        .iter()
        .filter(|window| window.parent_handle.as_u64() == dialog)
        .cloned()
        .collect();
    let at = children
        .iter()
        .position(|child| child.handle.as_u64() == control);
    let range = offered(&children, at.unwrap_or(0));
    let usable = |index: &usize| {
        children.get(*index).is_some_and(|child| {
            child.visible
                && child.style & crate::user32::WS_DISABLED == 0
                && child.style & wanted_style == wanted_style
        })
    };
    let found = match (at, previous) {
        (None, false) => range.clone().find(usable),
        (None, true) => range.clone().rev().find(usable),
        (Some(at), false) => (at + 1..range.end).chain(range.start..=at).find(usable),
        (Some(at), true) => (range.start..at)
            .rev()
            .chain((at..range.end).rev())
            .find(usable),
    };
    let found = found.and_then(|index| children.get(index));
    ctx.finish(found.map_or(control, |child| child.handle.as_u64()))
}

/// Handles `USER32.dll!GetNextDlgTabItem(HWND, HWND, BOOL)`.
pub fn handle_get_next_dlg_tab_item(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    next_item(ctx, |children, _| 0..children.len(), WS_TABSTOP)
}

/// Handles `USER32.dll!GetNextDlgGroupItem(HWND, HWND, BOOL)`: a group goes from
/// one control with `WS_GROUP` to the next.
pub fn handle_get_next_dlg_group_item(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    const WS_GROUP: u32 = 0x0002_0000;
    let group = |children: &[crate::WindowRecord], at: usize| {
        let starts = |child: &crate::WindowRecord| child.style & WS_GROUP != 0;
        let start = (0..=at)
            .rev()
            .find(|&index| children.get(index).is_some_and(starts));
        let start = start.unwrap_or(0);
        let length = children.iter().skip(at + 1).position(starts);
        start..length.map_or(children.len(), |length| at + 1 + length)
    };
    next_item(ctx, group, 0)
}

/// Advance keyboard focus across a dialog's `WS_TABSTOP` children.
///
/// `reverse` mirrors Shift+Tab. Focus wraps at both ends, matching Windows.
/// The move delivers `WM_KILLFOCUS(old)` + `WM_SETFOCUS(new)` via
/// [`deliver_focus_change`]; a guest-WndProc target returns a bridge signal
/// for the caller to propagate.
fn advance_dialog_focus(
    state: &mut WinApiState,
    engine: &mut dyn wie_cpu::CpuEngine,
    dialog_hwnd: u64,
    reverse: bool,
) -> Result<Option<WinApiControlSignal>> {
    let tabstop: Vec<crate::handles::Hwnd> = state
        .window_state()
        .windows
        .iter()
        .filter(|w| {
            w.parent_handle == crate::handles::Hwnd::from(dialog_hwnd)
                && w.visible
                && w.style & WS_TABSTOP != 0
        })
        .map(|w| w.handle)
        .collect();
    if tabstop.is_empty() {
        return Ok(None);
    }
    let len = tabstop.len();
    let current = state.window_state().focus_window_handle;
    // The field of a combo box stands for the combo box.
    let parent = find_window(state, current.as_u64()).map(|w| w.parent_handle);
    let current_index = tabstop
        .iter()
        .position(|&h| h == current || Some(h) == parent);
    let next_index = match (current_index, reverse) {
        (Some(index), false) => {
            if index.saturating_add(1) >= len {
                0
            } else {
                index.saturating_add(1)
            }
        }
        (Some(index), true) => {
            if index == 0 {
                len.saturating_sub(1)
            } else {
                index.saturating_sub(1)
            }
        }
        (None, false) => 0,
        (None, true) => len.saturating_sub(1),
    };
    let next = tabstop
        .get(next_index)
        .copied()
        .unwrap_or(crate::handles::Hwnd::NULL);
    state.window_state().focus_window_handle = next;
    state.window_state().touch_window_mirror();
    deliver_focus_change(
        state,
        engine,
        current.as_u64(),
        next.as_u64(),
        OuterReturn::Fixed(1),
    )
}

/// The dialog's default push button (`BS_DEFPUSHBUTTON`), in creation order.
#[must_use]
fn default_push_button(state: &WinApiState, dialog_hwnd: u64) -> Option<u64> {
    let window_state = state.try_window_state()?;
    let default: Vec<crate::handles::Hwnd> = window_state
        .windows
        .iter()
        .filter(|w| {
            w.parent_handle == crate::handles::Hwnd::from(dialog_hwnd)
                && w.visible
                && w.control_kind == Some(ControlClassKind::Button)
        })
        .filter(|w| {
            window_state
                .control_states
                .get(&w.handle)
                .is_some_and(ControlState::is_default_push)
        })
        .map(|w| w.handle)
        .collect();
    default.first().copied().map(crate::handles::Hwnd::as_u64)
}

/// The focused push button of a dialog, when the focus is one of its buttons.
///
/// Windows makes it the default one while it has the focus. A check box or a
/// radio button is not one.
#[must_use]
fn focused_dialog_button(state: &WinApiState, dialog_hwnd: u64) -> Option<u64> {
    let focus = state.try_window_state()?.focus_window_handle;
    state
        .try_window_state()?
        .windows
        .iter()
        .find(|w| {
            w.handle == focus
                && w.parent_handle == crate::handles::Hwnd::from(dialog_hwnd)
                && w.control_kind == Some(ControlClassKind::Button)
                && matches!(w.style & BS_TYPEMASK, 0 | BS_DEFPUSHBUTTON)
        })
        .map(|w| w.handle.as_u64())
}

/// Whether the Shift key is held (per the guest keyboard state).
fn vk_is_shift_down(state: &WinApiState) -> bool {
    state.try_window_state().is_some_and(|window_state| {
        window_state
            .keyboard_state
            .get(usize::try_from(VK_SHIFT).unwrap_or(0))
            & KEY_STATE_DOWN
            != 0
    })
}

/// Handles `USER32.dll!DefDlgProcA` (delegates to the default window proc).
pub fn handle_def_dlg_proc_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_default_window_procedure(ctx)
}
/// Handles `USER32.dll!DefDlgProcW`.
pub fn handle_def_dlg_proc_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    handle_default_window_procedure(ctx)
}
