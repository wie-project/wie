//! Native-alert helpers for the macOS MessageBox bridge.
//!
//! The MessageBoxA/W handlers return `MessageBoxBridgeRequested`; the runtime
//! drops the shared state lock and the registered bridge runs on the guest
//! thread. This module owns the bridge's host-side pieces: the Win32
//! `MB_*`/`ID*` constant mapping, the rfd dialog shape, the parent-window
//! resolution, and the no-parent fallback (a bare NSAlert — rfd's unparented
//! path prints a legacy `CFUserNotificationDisplayAlert` line on the main
//! thread).

use std::sync::Arc;

use winit::window::Window;

/// Win32 `MB_*` flag bits (the low nibble of `MB_ICONMASK`/`MB_TYPEMASK` picks
/// the button set; the next nibble the icon). The rfd bridge receives the raw
/// flag word from the guest's MessageBoxA/W call.
#[cfg(target_os = "macos")]
const MB_TYPEMASK: u32 = 0x0000_000F;
#[cfg(target_os = "macos")]
const MB_ICONMASK: u32 = 0x0000_00F0;
#[cfg(target_os = "macos")]
const MB_OK: u32 = 0x0000_0000;
#[cfg(target_os = "macos")]
const MB_OKCANCEL: u32 = 0x0000_0001;
#[cfg(target_os = "macos")]
const MB_YESNOCANCEL: u32 = 0x0000_0003;
#[cfg(target_os = "macos")]
const MB_YESNO: u32 = 0x0000_0004;
#[cfg(target_os = "macos")]
const MB_ICONERROR: u32 = 0x0000_0010;
#[cfg(target_os = "macos")]
const MB_ICONQUESTION: u32 = 0x0000_0020;
#[cfg(target_os = "macos")]
const MB_ICONWARNING: u32 = 0x0000_0030;
#[cfg(target_os = "macos")]
const MB_ICONINFORMATION: u32 = 0x0000_0040;

/// Win32 standard dialog-command ids (`WM_COMMAND` wParam lows).
#[cfg(target_os = "macos")]
const IDOK: i32 = 1;
#[cfg(target_os = "macos")]
const IDCANCEL: i32 = 2;
#[cfg(target_os = "macos")]
const IDYES: i32 = 6;
#[cfg(target_os = "macos")]
const IDNO: i32 = 7;

/// Map Win32 `MB_*` flag bits to rfd's dialog shape.
///
/// The low nibble selects the button set, the next nibble the icon. rfd has no
/// `Question` level, so `MB_ICONQUESTION` falls back to `Info`. Unknown bits
/// fall back to the MB_OK / no-icon defaults, matching real MessageBox.
#[cfg(target_os = "macos")]
pub(super) fn map_message_box_buttons(mb_type: u32) -> (rfd::MessageButtons, rfd::MessageLevel) {
    let buttons = match mb_type & MB_TYPEMASK {
        MB_OK => rfd::MessageButtons::Ok,
        MB_OKCANCEL => rfd::MessageButtons::OkCancel,
        MB_YESNOCANCEL => rfd::MessageButtons::YesNoCancel,
        MB_YESNO => rfd::MessageButtons::YesNo,
        // Unknown button bits fall back to Ok (matching real MessageBox).
        _ => rfd::MessageButtons::Ok,
    };
    let level = match mb_type & MB_ICONMASK {
        MB_ICONERROR => rfd::MessageLevel::Error,
        MB_ICONWARNING => rfd::MessageLevel::Warning,
        MB_ICONINFORMATION | MB_ICONQUESTION => rfd::MessageLevel::Info,
        // No icon bits (plain MB_OK) also read as Info.
        _ => rfd::MessageLevel::Info,
    };
    (buttons, level)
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
    use objc2_app_kit::{
        NSAlert, NSAlertFirstButtonReturn, NSAlertSecondButtonReturn, NSAlertStyle,
    };
    use objc2_foundation::NSString;

    let (buttons, level) = map_message_box_buttons(mb_type);
    run_on_main(|mtm| {
        // `new(mtm)` is the main-thread-only constructor (NSAlert is a
        // MainThreadOnly class); the returned Retained owns the alert.
        let alert = NSAlert::new(mtm);
        alert.setMessageText(&NSString::from_str(caption));
        alert.setInformativeText(&NSString::from_str(text));
        let style = match level {
            rfd::MessageLevel::Error => NSAlertStyle::Critical,
            rfd::MessageLevel::Warning => NSAlertStyle::Warning,
            rfd::MessageLevel::Info => NSAlertStyle::Informational,
        };
        alert.setAlertStyle(style);
        // First added button is the default (rightmost, Enter). The order
        // mirrors the Win32 button set so the response index maps to the id.
        let titles: &[&str] = match buttons {
            rfd::MessageButtons::Ok => &["OK"],
            rfd::MessageButtons::OkCancel => &["OK", "Cancel"],
            rfd::MessageButtons::YesNoCancel => &["Yes", "No", "Cancel"],
            rfd::MessageButtons::YesNo => &["Yes", "No"],
            // Unknown button bits fall back to Ok (matching real MessageBox).
            _ => &["OK"],
        };
        for title in titles {
            // Appends a button to the owned alert; the returned NSButton is
            // dropped (the alert retains it).
            drop(alert.addButtonWithTitle(&NSString::from_str(title)));
        }
        // `runModal` on the main thread (we are inside run_on_main) blocks
        // until the user clicks — MessageBox semantics; the guest thread is
        // blocked in the bridge.
        let response = alert.runModal();
        if response == NSAlertFirstButtonReturn {
            match buttons {
                rfd::MessageButtons::YesNo | rfd::MessageButtons::YesNoCancel => IDYES,
                _ => IDOK,
            }
        } else if response == NSAlertSecondButtonReturn {
            match buttons {
                rfd::MessageButtons::YesNo | rfd::MessageButtons::YesNoCancel => IDNO,
                _ => IDCANCEL,
            }
        } else {
            // Third button (and any unknown response) is the Cancel slot.
            IDCANCEL
        }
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
fn ns_window_of(window: &Arc<Window>) -> Option<objc2::rc::Retained<objc2_app_kit::NSWindow>> {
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
