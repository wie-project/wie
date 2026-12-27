//! Native-alert helpers for the macOS MessageBox bridge.
//!
//! The MessageBoxA/W handlers return `MessageBoxBridgeRequested`; the runtime
//! drops the shared state lock and the registered bridge runs on the guest
//! thread. This module owns the host side: the Win32 button sets, and a bare
//! NSAlert (rfd's unparented path prints a legacy
//! `CFUserNotificationDisplayAlert` line on the main thread).

use std::sync::Arc;

use winit::window::Window;

/// Win32 standard dialog-command ids (`WM_COMMAND` wParam lows).
#[cfg(target_os = "macos")]
const IDCANCEL: i32 = 2;

/// The buttons of a `MessageBox` (`MB_TYPEMASK`), as `(id, label)`. A value
/// Windows does not define gets a plain OK.
#[cfg(target_os = "macos")]
pub(super) fn message_box_buttons(mb_type: u32) -> &'static [(i32, &'static str)] {
    match mb_type & 0xF {
        1 => &[(1, "OK"), (IDCANCEL, "Cancel")],
        2 => &[(3, "Abort"), (4, "Retry"), (5, "Ignore")],
        3 => &[(6, "Yes"), (7, "No"), (IDCANCEL, "Cancel")],
        4 => &[(6, "Yes"), (7, "No")],
        5 => &[(4, "Retry"), (IDCANCEL, "Cancel")],
        6 => &[(IDCANCEL, "Cancel"), (10, "Try Again"), (11, "Continue")],
        _ => &[(1, "OK")],
    }
}

/// Which of those buttons Return presses (`MB_DEFBUTTON1` to `4`); Windows takes
/// the first when the box has no such button.
#[cfg(target_os = "macos")]
pub(super) fn default_button(mb_type: u32, count: usize) -> usize {
    usize::try_from((mb_type >> 8) & 0xF)
        .ok()
        .filter(|&index| index < count)
        .unwrap_or(0)
}

/// Show a MessageBox as a bare NSAlert, on the main thread.
///
/// This is the whole MessageBox path, not a fallback. `rfd`'s
/// `MessageDialog::show()` routes to the legacy `CFUserNotificationDisplayAlert`
/// API whenever it has no parent, and it decides that from the raw window
/// handle: a MessageBox raised before the first frame has none, and one raised
/// while its owner is being torn down resolves none either — a guest asking
/// "save changes?" as it closes is exactly that case, and it printed
/// "CFUserNotificationDisplayAlert: called from main application thread, will
/// block waiting for a response" on the way out. `runModal` is app-modal, which
/// is what the Win32 call does to its owner, and never touches that API.
#[cfg(target_os = "macos")]
pub(super) fn show_ns_alert(caption: &str, text: &str, mb_type: u32) -> i32 {
    use dispatch2::run_on_main;
    use objc2_app_kit::{NSAlert, NSAlertFirstButtonReturn, NSAlertStyle};
    use objc2_foundation::NSString;

    let buttons = message_box_buttons(mb_type);
    if let Some(label) = crate::gui::file_dialog::next_scripted_answer() {
        let button = buttons.iter().find(|(_, it)| *it == label);
        tracing::info!(target: "wiegui", %label, ?button, "message box answered by the script");
        return button.map_or(IDCANCEL, |(id, _)| *id);
    }
    run_on_main(|mtm| {
        // `new(mtm)` is the main-thread-only constructor (NSAlert is a
        // MainThreadOnly class); the returned Retained owns the alert.
        let alert = NSAlert::new(mtm);
        alert.setMessageText(&NSString::from_str(caption));
        alert.setInformativeText(&NSString::from_str(text));
        // `MB_ICONMASK`: error, warning, and everything AppKit has no icon for.
        alert.setAlertStyle(match mb_type & 0xF0 {
            0x10 => NSAlertStyle::Critical,
            0x30 => NSAlertStyle::Warning,
            _ => NSAlertStyle::Informational,
        });
        let default = default_button(mb_type, buttons.len());
        for (index, (id, title)) in buttons.iter().enumerate() {
            let button = alert.addButtonWithTitle(&NSString::from_str(title));
            // AppKit gives Return to the first button and Escape to one named
            // "Cancel"; the guest may want another default.
            button.setKeyEquivalent(&NSString::from_str(if index == default {
                "\r"
            } else if *id == IDCANCEL {
                "\u{1b}"
            } else {
                ""
            }));
        }
        // `runModal` on the main thread (we are inside run_on_main) blocks
        // until the user clicks — MessageBox semantics; the guest thread is
        // blocked in the bridge. Button responses count up from the first.
        let response = alert.runModal();
        usize::try_from(response.saturating_sub(NSAlertFirstButtonReturn))
            .ok()
            .and_then(|index| buttons.get(index))
            .map_or(IDCANCEL, |(id, _)| *id)
    })
}

/// Show a task dialog as an NSAlert, on the main thread.
///
/// The same bare app-modal alert as [`show_ns_alert`], with the guest's own
/// button labels and its "don't ask again" checkbox.
#[cfg(target_os = "macos")]
pub(super) fn show_task_dialog(
    request: &wie_runtime::host::TaskDialogRequest,
) -> wie_runtime::host::TaskDialogPick {
    use dispatch2::run_on_main;
    use objc2_app_kit::{
        NSAlert, NSAlertFirstButtonReturn, NSAlertStyle, NSControlStateValueOff,
        NSControlStateValueOn,
    };
    use objc2_foundation::NSString;

    if let Some(label) = crate::gui::file_dialog::next_scripted_answer() {
        let button = request.buttons.iter().find(|(_, it)| *it == label);
        tracing::info!(target: "wiegui", %label, ?button, "task dialog answered by the script");
        return wie_runtime::host::TaskDialogPick {
            id: button.map_or(IDCANCEL, |(id, _)| *id),
            checked: false,
        };
    }
    run_on_main(|mtm| {
        let alert = NSAlert::new(mtm);
        alert.setMessageText(&NSString::from_str(&request.message));
        alert.setInformativeText(&NSString::from_str(&request.detail));
        if request.warning {
            alert.setAlertStyle(NSAlertStyle::Warning);
        }
        for (id, label) in &request.buttons {
            let button = alert.addButtonWithTitle(&NSString::from_str(label));
            // AppKit gives Escape only to a button named "Cancel" in English.
            if *id == IDCANCEL {
                button.setKeyEquivalent(&NSString::from_str("\u{1b}"));
            }
        }
        let checkbox = request.checkbox.as_ref().and_then(|(label, checked)| {
            alert.setShowsSuppressionButton(true);
            let button = alert.suppressionButton()?;
            button.setTitle(&NSString::from_str(label));
            button.setState(if *checked {
                NSControlStateValueOn
            } else {
                NSControlStateValueOff
            });
            Some(button)
        });
        // Button responses count up from the first; anything else is an alert
        // the system closed.
        let response = alert.runModal();
        let index = usize::try_from(response.saturating_sub(NSAlertFirstButtonReturn)).ok();
        wie_runtime::host::TaskDialogPick {
            id: index
                .and_then(|index| request.buttons.get(index))
                .map_or(IDCANCEL, |(id, _)| *id),
            checked: checkbox.is_some_and(|button| button.state() == NSControlStateValueOn),
        }
    })
}

/// Show a guest's context menu and wait for the pick.
#[cfg(target_os = "macos")]
pub(super) fn show_context_menu(items: &[wie_runtime::MenuNode], point: (i32, i32)) -> Option<u32> {
    if let Some(title) = crate::gui::file_dialog::next_scripted_answer() {
        let id = crate::gui::menu_bar::find_item(items, &title);
        tracing::info!(target: "wiegui", %title, ?id, "context menu answered by the script");
        return id;
    }
    dispatch2::run_on_main(|_| crate::gui::menu_bar::show_context_menu(items, point))
}

/// Bring `window`'s NSWindow to the front of its window level.
///
/// winit 0.30 exposes no window-ordering API, so the guest z-order is
/// mirrored through AppKit directly: winit's raw window handle exposes the
/// backing NSView, whose owning NSWindow answers `orderFront`. Best-effort —
/// a window whose raw handle is not AppKit, or whose view is not yet in a
/// window, is skipped. Runs on the main (event-loop) thread, where AppKit
/// ordering is valid.
#[cfg(target_os = "macos")]
pub(super) fn order_window_front(window: &Arc<Window>) {
    if let Some(ns_window) = ns_window_of(window) {
        ns_window.orderFront(None);
    }
}

/// Keep `window` right above `owner`, moving with it. Hiding a window undoes
/// this, so it is asked again for each frame.
#[cfg(target_os = "macos")]
pub(super) fn attach_to_owner(window: &Arc<Window>, owner: &Arc<Window>) {
    if let Some(ns_window) = ns_window_of(window)
        && ns_window.parentWindow().is_none()
        && let Some(ns_owner) = ns_window_of(owner)
    {
        add_child_window(&ns_owner, &ns_window);
    }
}

#[cfg(target_os = "macos")]
#[expect(unsafe_code)]
fn add_child_window(owner: &objc2_app_kit::NSWindow, window: &objc2_app_kit::NSWindow) {
    // SAFETY: both are live windows of this application, on the main thread, and
    // `window` has no parent yet; AppKit releases the link when either closes.
    unsafe { owner.addChildWindow_ordered(window, objc2_app_kit::NSWindowOrderingMode::Above) };
}

/// Make a window cover its screen between the menu bar and the Dock, at once.
#[cfg(target_os = "macos")]
pub(super) fn fill_screen(window: &Arc<Window>) {
    if let Some(ns_window) = ns_window_of(window)
        && let Some(screen) = ns_window.screen()
    {
        ns_window.setFrame_display(screen.visibleFrame(), true);
    }
}

#[cfg(target_os = "macos")]
#[expect(unsafe_code)]
pub(super) fn ns_window_of(
    window: &Arc<Window>,
) -> Option<objc2::rc::Retained<objc2_app_kit::NSWindow>> {
    use objc2_app_kit::NSView;
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = window.window_handle().ok()?;
    let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
        return None;
    };
    // SAFETY: `ns_view` is the live NSView backing this winit window — winit
    // retains it for the window's lifetime, and this runs on the main thread
    // where the AppKit view hierarchy is valid.
    let view: &NSView = unsafe { &*appkit.ns_view.as_ptr().cast::<NSView>() };
    view.window()
}
