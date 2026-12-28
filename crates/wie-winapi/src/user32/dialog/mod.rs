//! Modal dialog machinery: `CreateDialogParamA/W`,
//! `CreateDialogIndirectParamA/W`, `EndDialog`, `IsDialogMessageA/W`,
//! `GetDlgItem*`, `SetDlgItemText*`, `DefDlgProc*`.
//!
//! The modal loop itself runs in-guest as a `GuestStubKind::DialogBoxParam`
//! stub (see `wie-runtime/src/guest_stubs.rs`); every piece of dialog logic
//! lives here on the host, split by concern:
//!
//! * [`template`] — `hInstance`+id template resolution (with the synthesized
//!   fallback when the id is missing) and the `lpTemplate`-in-guest-memory
//!   parse the indirect pair uses.
//! * [`modal`] — the modal lifecycle: dialog window/child construction and
//!   `EndDialog` teardown.
//! * [`proc`] — the dialog-proc surface: `IsDialogMessage` keyboard routing
//!   and `DefDlgProc`.
//! * [`api`] — the `GetDlgItem*` / `SetDlgItemText*` / `SendDlgItemMessageA/W`
//!   accessors.
//! * [`paint`] — face + border painting.
//!
//! Deferred (documented in the structural-tier design): mnemonics, arrow-key
//! navigation, `WM_GETDLGCODE`-driven navigation.

use crate::handles::Hwnd;
use crate::state::WindowFlags;
use crate::user32::window::{WA_INACTIVE, default_activate, owner_of};
use crate::user32::wm::WinMsg;
use crate::user32::{
    GuestCallbackRequest, IDCANCEL, WM_CLOSE, WM_COMMAND, WS_DISABLED, WinApiControlSignal,
    WinApiState, deliver_focus_change, find_window, find_window_mut, message,
};
use crate::{OuterReturn, WindowRecord};
use anyhow::Result;

const WM_ACTIVATE: u32 = WinMsg::WM_ACTIVATE.as_u32();

mod api;
mod modal;
mod native;
mod paint;
mod proc;
mod template;

pub(crate) use native::{NativePanelCtx, NativePanelKind};
pub(crate) use paint::paint_dialog;

/// The unified result contract for a finished modal session.
///
/// Both modal mechanisms funnel into this one return contract: the in-guest
/// modal loop's `EndDialog` result (written to the guest result slot) and the
/// native bridge's host-side pick. [`ModalFrame::finish`] consumes it for the
/// shared bookkeeping; the per-kind tails (subtree removal, session close,
/// panel cleanup) stay per-site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModalResult {
    /// The modal completed with a result value (`IDOK`, `IDYES`, …).
    Ok(u64),
    /// The modal was cancelled (`IDCANCEL`, a `None` native pick).
    Cancel,
}

/// One in-flight modal session's lifecycle bookkeeping.
///
/// Created by [`ModalFrame::activate`] when the modal opens (the "up" half)
/// and consumed by [`ModalFrame::finish`] when it closes (the "down" half).
/// The frame carries everything the shared teardown needs that is NOT
/// derivable once the modal window is gone: the previous active window (the
/// owner, restored and invalidated on finish) and whether the modal took
/// keyboard focus at activation.
#[derive(Debug, Clone)]
pub(crate) struct ModalFrame {
    /// The modal window: the dialog hwnd (template / file / font dialogs) or,
    /// for a native bridge with no guest window, the window that was active
    /// when the panel launched.
    pub(crate) active: Hwnd,
    /// The window the user returns to when the modal closes: the modal's
    /// owner (the dialog's parent, or the window that was active when a
    /// native panel launched). Restored and invalidated by
    /// [`ModalFrame::finish`].
    pub(crate) previous_active: Hwnd,
    /// The focus the modal took at activation (`None` = it left focus alone,
    /// so [`ModalFrame::finish`] restores nothing).
    pub(crate) focus: Option<Hwnd>,
    /// The windows invalidated at activation (the first-paint subtree).
    pub(crate) subtree: Vec<Hwnd>,
    /// A `DialogBox` loop runs this dialog, and ends when it closes.
    pub(crate) modal: bool,
    /// The owner this dialog disabled, enabled again when it closes.
    pub(crate) disabled_owner: Option<Hwnd>,
}

impl ModalFrame {
    /// Activate a freshly created modal session: bump the queue's dialog depth
    /// (an empty `GetMessage` must yield, not synthesize the regression-mode
    /// WM_QUIT), hand activation to the modal, move keyboard focus to its
    /// initial control, and mark the given subtree invalidated so the first
    /// empty `GetMessage` synthesizes the WM_PAINTs (dialog face + controls).
    ///
    /// Shared by the three modal-dialog builders — `CreateDialogParamA/W`, the
    /// comdlg32 open-file dialog, and the comdlg32 font dialog — and by the
    /// native bridge launches (print, MessageBox), which pass the window that
    /// was active when the panel opened as `dialog_hwnd`, no focus, and an
    /// empty subtree. The subtree is explicit (not derived from `dialog_hwnd`)
    /// because the builders differ in which children they seed with a first
    /// paint: the font dialog, for example, paints its listboxes and effect
    /// buttons but not its labels or OK/Cancel.
    ///
    /// `focus_hwnd == None` leaves the current focus untouched (a dialog
    /// without a `WS_TABSTOP` child keeps the owner's focus). Returns the
    /// `deliver_focus_change` bridge signal, which callers discard — the
    /// dialog-specific tail (planted modal-loop stub vs `WM_INITDIALOG` guest
    /// callback) runs after this returns.
    pub(crate) fn activate(
        state: &mut WinApiState,
        engine: &mut dyn wie_cpu::CpuEngine,
        dialog_hwnd: u64,
        focus_hwnd: Option<u64>,
        subtree: &[u64],
    ) -> Result<(ModalFrame, Option<WinApiControlSignal>)> {
        // Capture the window the user returns to BEFORE the modal takes over:
        // `ModalFrame::finish` restores it, and at finish time the modal window
        // may already be gone (the per-site subtree-removal tail runs first).
        // This is the modal's OWNER — the dialog's parent when it has one (the
        // active-window slot is not always set in synthetic/headless sessions,
        // while the dialog's parent always is), else the window that was
        // active at activation (the native-bridge shape, where the panel
        // covers the active window).
        let previous_active = state.window_state().active_window_handle;
        let owner = match owner_of(state, dialog_hwnd) {
            0 => previous_active,
            owner => Hwnd::from(owner),
        };

        {
            let mut queue = state.lock_message_queue();
            queue.dialog_depth = queue.dialog_depth.saturating_add(1);
            tracing::debug!(
                target: "wiegui",
                depth = queue.dialog_depth,
                "dialog depth up"
            );
        }
        // A modal dialog takes activation (real Windows): GetActiveWindow must
        // return the dialog while it is open — guests post Enter/keys to it.
        state.window_state().active_window_handle = Hwnd::from(dialog_hwnd);

        // Initial keyboard focus: the focused control receives WM_SETFOCUS
        // (host-side — controls have no guest WndProc, so no bridge signal).
        let mut signal = None;
        if let Some(focus_hwnd) = focus_hwnd {
            state.window_state().focus_window_handle = Hwnd::from(focus_hwnd);
            state.window_state().touch_window_mirror();
            signal =
                deliver_focus_change(state, engine, 0, focus_hwnd, OuterReturn::Fixed(focus_hwnd))?;
        }

        // Mark the subtree invalidated so the first empty GetMessage paints
        // the dialog face + controls.
        for &hwnd in subtree {
            if let Some(window) = find_window_mut(state, hwnd) {
                window.invalidate();
            }
        }

        let frame = ModalFrame {
            active: Hwnd::from(dialog_hwnd),
            previous_active: owner,
            focus: focus_hwnd.map(Hwnd::from),
            subtree: subtree.iter().map(|&hwnd| Hwnd::from(hwnd)).collect(),
            modal: false,
            disabled_owner: None,
        };
        Ok((frame, signal))
    }

    /// Make this the dialog of a `DialogBox` call: `owner` takes no input until
    /// it closes.
    // shortcut: the owner gets no WM_ENABLE, until an app is found to rely on it.
    fn make_modal(&mut self, state: &mut WinApiState, owner: u64) {
        self.modal = true;
        if let Some(window) = find_window_mut(state, owner)
            && window.style & WS_DISABLED == 0
        {
            window.style |= WS_DISABLED;
            self.disabled_owner = Some(Hwnd::from(owner));
        }
    }

    /// Undo [`Self::make_modal`]'s hold on the owner.
    fn enable_owner(&self, state: &mut WinApiState) {
        if let Some(owner) = self.disabled_owner
            && let Some(window) = find_window_mut(state, owner.as_u64())
        {
            window.style &= !WS_DISABLED;
        }
    }

    /// Finish this modal session: the shared "down" half symmetric to
    /// [`ModalFrame::activate`].
    ///
    /// Decrements the queue's dialog depth (the single decrement point — the
    /// `WM_QUIT` the `EndDialog` tail posts is just a message, consumed by the
    /// loop with no bookkeeping), restores activation to the previous active
    /// window (the owner, captured in `activate`), hands keyboard focus back to
    /// the owner when the modal took it, and invalidates the owner with the
    /// erase pattern `EndDialog` uses so its next repaint erases the modal's
    /// region.
    ///
    /// The per-kind TAILS stay per-site: template-dialog window-subtree removal
    /// (`EndDialog`), file/font session close, native-bridge panel cleanup. The
    /// native bridge is not forced into the loop's shape — its frame is created
    /// and finished around the two-entry bridge flow instead. A dialog that
    /// closed with NO stored frame (a hand-built dialog or a double close) has
    /// nothing to restore; only the depth balances — see
    /// [`finish_modal_without_frame`].
    ///
    /// Returns the `deliver_focus_change` bridge signal when a guest-WndProc
    /// owner must run first (the caller returns it as `Err(..)`; the outer API
    /// call then completes with the modal result's value).
    pub(crate) fn finish(
        self,
        state: &mut WinApiState,
        engine: &mut dyn wie_cpu::CpuEngine,
        result: ModalResult,
    ) -> Result<Option<WinApiControlSignal>> {
        // Depth down, symmetric with activate's saturating_add.
        {
            let mut queue = state.lock_message_queue();
            queue.dialog_depth = queue.dialog_depth.saturating_sub(1);
            tracing::debug!(
                target: "wiegui",
                depth = queue.dialog_depth,
                "dialog depth down"
            );
        }

        self.enable_owner(state);

        // Restore activation to the window that owned the modal.
        state.window_state().active_window_handle = self.previous_active;

        // Restore keyboard focus to the owner when the modal took it at
        // activation. `deliver_focus_change` dispatches host-side controls in
        // place and bridges guest WndProcs / dialog procs; the outer API call the
        // bridge completes carries the modal result's value.
        let mut signal = None;
        if self.focus.is_some() {
            let owner = self.previous_active;
            if owner != Hwnd::NULL {
                let current_focus = state.window_state().focus_window_handle;
                if current_focus != owner {
                    state.window_state().focus_window_handle = owner;
                    state.window_state().touch_window_mirror();
                    signal = deliver_focus_change(
                        state,
                        engine,
                        current_focus.as_u64(),
                        owner.as_u64(),
                        OuterReturn::Fixed(modal_result_value(result)),
                    )?;
                }
            }
        }

        // Invalidate the owner with the erase pattern EndDialog uses: the dialog
        // composited into its surface, so the next cycle repaints the class-brush
        // background over the dialog region and every remaining control over the
        // face. The owner is the modal window's parent when it still exists (the
        // per-site subtree-removal tail runs before this in the EndDialog path,
        // so the captured `previous_active` carries it), else the window that was
        // active at activation.
        let owner = find_window(state, self.active.as_u64())
            .filter(|window| window.parent_handle != Hwnd::NULL)
            .map_or(self.previous_active, |window| window.parent_handle);
        if owner != Hwnd::NULL
            && let Some(window) = find_window_mut(state, owner.as_u64())
        {
            window.invalidate();
            window.flags.insert(WindowFlags::ERASE_BACKGROUND);
        }
        invalidate_subtree(state, owner);

        // A top-level created WITHOUT `WS_VISIBLE` (RNotepad's main window —
        // it shows its children, not itself) never repaints through the paint
        // synthesizer, so the owner's own erase can never cover the modal's
        // vacated face. The window that actually sits BENEATH the dialog in
        // the owner surface — the main EDIT — must repaint over it, and an
        // EDIT repaints only its pending row band (a caret blink leaves a
        // 1-row band). Reset every EDIT in the owner subtree to a FULL
        // repaint so the next synthesized WM_PAINT covers the whole client —
        // the "Cancel takes two clicks" fix (mirrors comdlg32/find.rs): the
        // first click closed the dialog but its face stayed in the frame
        // until an unrelated repaint hid it.
        crate::user32::controls::reset_edit_bands_in_subtree(state, owner.as_u64());

        // Defensive, symmetric with activate's first-paint invalidation: any
        // modal window that survived its family's teardown tail (a future closer
        // that forgets to remove the subtree) still ends invalidated instead of
        // lingering painted on the owner surface.
        for &hwnd in &self.subtree {
            if let Some(window) = find_window_mut(state, hwnd.as_u64()) {
                window.invalidate();
            }
        }

        Ok(signal)
    }
}

/// The frame-less modal teardown: `EndDialog`'s hand-built / double-close path.
///
/// When a dialog closes with no stored [`ModalFrame`] (the builder never ran
/// `activate`, or the close already consumed the frame), there is nothing to
/// restore — activation and focus were never taken — but the queue depth still
/// balances so a stale depth cannot swallow the next command.
pub(crate) fn finish_modal_without_frame(state: &mut WinApiState) {
    let mut queue = state.lock_message_queue();
    queue.dialog_depth = queue.dialog_depth.saturating_sub(1);
}

/// The call of a dialog's procedure with one message.
#[must_use]
pub(crate) fn proc_request(
    dialog: &WindowRecord,
    message: u32,
    word_parameter: u64,
    long_parameter: u64,
) -> GuestCallbackRequest {
    let window_handle = dialog.handle.as_u64();
    GuestCallbackRequest {
        callback_address: dialog.dialog_proc,
        window_handle,
        message,
        word_parameter,
        long_parameter,
        unicode: dialog.dialog_unicode,
        outer_return: OuterReturn::DialogMessage {
            window_handle,
            message,
            word_parameter,
        },
    }
}

/// `DefDlgProc`: what happens to a message the dialog's procedure did not handle.
pub(crate) fn default_message(
    state: &mut WinApiState,
    engine: &mut dyn wie_cpu::CpuEngine,
    dialog: u64,
    message: u32,
    word_parameter: u64,
) -> Result<Option<GuestCallbackRequest>> {
    if find_window(state, dialog).is_none() {
        return Ok(None);
    }
    match message {
        // The close button cancels, unless the dialog greyed Cancel out.
        WM_CLOSE => {
            let cancel = state
                .window_state()
                .windows
                .iter()
                .find(|w| w.parent_handle == Hwnd::from(dialog) && w.menu_handle == IDCANCEL)
                .map(|w| (w.handle.as_u64(), w.style & WS_DISABLED == 0));
            if let (button, true) = cancel.unwrap_or((0, true)) {
                state.post_message(Hwnd::from(dialog), WM_COMMAND, IDCANCEL, button)?;
            }
            Ok(None)
        }
        // The control that had the focus gets it back.
        WM_ACTIVATE => {
            let focused = state.window_state().focus_window_handle;
            let inside = message::descends_from_window(state, focused.as_u64(), dialog);
            let frames = &mut state.window_state().modal_frames;
            let mut last = None;
            if let Some(frame) = frames.get_mut(&Hwnd::from(dialog)) {
                if inside && word_parameter & 0xffff == WA_INACTIVE {
                    frame.focus = Some(focused);
                }
                last = frame.focus;
            }
            let focus = last
                .map(Hwnd::as_u64)
                .filter(|&control| find_window(state, control).is_some())
                .unwrap_or(dialog);
            let signal = default_activate(state, engine, dialog, word_parameter, focus)?;
            Ok(match signal {
                Some(WinApiControlSignal::GuestCallbackRequested { request }) => Some(request),
                _ => None,
            })
        }
        _ => Ok(None),
    }
}

/// A window is gone for good. When it is a dialog that nothing ended, end what
/// it still holds.
pub(crate) fn destroyed(state: &mut WinApiState, window: u64) {
    let frames = &mut state.window_state().modal_frames;
    let Some(frame) = frames.remove(&Hwnd::from(window)) else {
        return;
    };
    frame.enable_owner(state);
    finish_modal_without_frame(state);
    if frame.modal {
        // Either the guest destroyed it, and its loop must end; or the loop read
        // the `WM_QUIT` of the application, which the outer loop needs too.
        let tid = state.kernel.threads.current_tid();
        state.lock_message_queue().push_quit_first(tid, 0);
    }
}

/// The numeric value a modal result contributes to the outer API return of a
/// bridged focus message (the WndProc's messages complete the modal-closing
/// API call).
#[must_use]
fn modal_result_value(result: ModalResult) -> u64 {
    match result {
        ModalResult::Ok(value) => value,
        ModalResult::Cancel => 0,
    }
}

/// Mark `hwnd` and every descendant invalidated so the next paint cycle
/// repaints the whole subtree in one pass — the full-window rerender after a
/// modal dialog closes (the dialog composited into the owner surface, so the
/// owner background and all remaining controls must repaint over its region).
pub(crate) fn invalidate_subtree(state: &mut WinApiState, hwnd: Hwnd) {
    if let Some(window) = find_window_mut(state, hwnd.as_u64()) {
        window.invalidate();
    }
    let mut frontier: Vec<Hwnd> = vec![hwnd];
    while !frontier.is_empty() {
        let mut next: Vec<Hwnd> = Vec::new();
        for window in &mut state.window_state().windows {
            if frontier.contains(&window.parent_handle) {
                window.invalidate();
                next.push(window.handle);
            }
        }
        frontier = next;
    }
}

pub use api::{
    handle_check_dlg_button, handle_check_radio_button, handle_get_dlg_item_a,
    handle_get_dlg_item_int, handle_get_dlg_item_text_a, handle_get_dlg_item_text_w,
    handle_get_dlg_item_w, handle_is_dlg_button_checked, handle_send_dlg_item_message_a,
    handle_send_dlg_item_message_w, handle_set_dlg_item_int, handle_set_dlg_item_text_a,
    handle_set_dlg_item_text_w,
};
pub use modal::{
    handle_create_dialog_indirect_param_a, handle_create_dialog_indirect_param_w,
    handle_create_dialog_param_a, handle_create_dialog_param_w, handle_dialog_box_indirect_param_a,
    handle_dialog_box_indirect_param_w, handle_end_dialog,
};
pub use proc::{
    handle_def_dlg_proc_a, handle_def_dlg_proc_w, handle_get_next_dlg_group_item,
    handle_get_next_dlg_tab_item, handle_is_dialog_message_a, handle_is_dialog_message_w,
};
