//! Interactive open/save file dialogs (host side).
//!
//! Wine's `comdlg32.dll` owns every other common dialog, but the open/save
//! panels are native macOS panels: WIE serves `GetOpenFileNameA/W` and
//! `GetSaveFileNameA/W` itself (`wie-winapi`'s `comdlg32` module) and this
//! module is the GUI integration point that registers the rfd
//! `NSOpenPanel`/`NSSavePanel` bridge on a `--gui` session.
//!
//! The guest thread parks inside the bridge until the user picks, which is
//! dialog semantics — the same seam as the MessageBox alert — and the handler's
//! re-entry writes the pick back into the guest's `OPENFILENAME`. Headless runs
//! and `trace` register no bridge, so those handlers answer "cancelled" instead
//! of hanging.
//!
//! Path translation is not done here: the pick is a host path, and `wie-winapi`
//! maps it back to `C:\…`/`D:\…` (mounting an out-of-volume pick as a single
//! host file) when it writes the result.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Mutex;

use wie_runtime::GuestHandle;

use super::app::ParentWindowSlots;

/// Answers an input script queued (`pick <path or button>`): a panel or alert
/// takes the next one instead of opening, since nobody is there to click in it.
static SCRIPTED_ANSWERS: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());

/// Answer the next native panel or alert with `answer`.
pub(crate) fn script_answer(answer: String) {
    if let Ok(mut answers) = SCRIPTED_ANSWERS.lock() {
        answers.push_back(answer);
    }
}

/// The scripted answer for a panel about to open, if any.
pub(crate) fn next_scripted_answer() -> Option<String> {
    SCRIPTED_ANSWERS.lock().ok()?.pop_front()
}

/// Register the native open/save panel bridge on a GUI session.
///
/// Must run before the guest executes (right after the session is created, next
/// to the MessageBox and print bridges), so the bridge exists before the first
/// `GetOpenFileName` call reaches the handler.
#[cfg(target_os = "macos")]
pub fn register_native_file_dialog_bridge(handle: &GuestHandle, window_slots: ParentWindowSlots) {
    let panel_handle = handle.clone();
    handle.set_file_dialog_bridge(Box::new(move |request| {
        show_native_file_dialog(request, &panel_handle, &window_slots)
    }));
}

/// Resolve the winit window the panel should parent to.
///
/// The FOCUSED window's top-level is the natural parent — a panel raised from a
/// second top-level belongs to THAT window — with the primary window (the first
/// guest window) next and any live host window last. `None` when no host window
/// exists yet (a panel opened before the first frame): rfd then shows it as its
/// own window, which is what Windows does for a dialog with no owner.
#[cfg(target_os = "macos")]
fn resolve_panel_parent(
    handle: &GuestHandle,
    window_slots: &ParentWindowSlots,
) -> Option<std::sync::Arc<winit::window::Window>> {
    let preferred = handle
        .focused_top_level()
        .or_else(|| handle.first_guest_window_handle());
    let map = window_slots.lock().ok()?;
    preferred
        .and_then(|hwnd| map.get(&hwnd).cloned())
        .or_else(|| map.values().next().cloned())
}

/// Show one native file panel from the bridge callback.
///
/// Runs on the guest thread; rfd dispatches the panel to the main thread and
/// blocks until the user dismisses it, so the guest parks with correct dialog
/// semantics. The panel is parented to the focused (or primary) winit window
/// when one exists, starts in the guest directory mapped through the bottle,
/// and carries the guest's filter groups as macOS file types.
#[cfg(target_os = "macos")]
fn show_native_file_dialog(
    request: &wie_runtime::host::FileDialogRequest,
    handle: &GuestHandle,
    window_slots: &ParentWindowSlots,
) -> Option<wie_runtime::host::FileDialogPick> {
    if let Some(path) = next_scripted_answer().map(PathBuf::from) {
        tracing::info!(target: "wiegui", ?request, ?path, "native file panel answered by the script");
        return Some(wie_runtime::host::FileDialogPick {
            host_paths: vec![path],
        });
    }
    let mut dialog = rfd::FileDialog::new();
    if let Some(parent) = resolve_panel_parent(handle, window_slots) {
        dialog = dialog.set_parent(parent.as_ref());
    }
    if let Some(directory) = &request.initial_host_dir {
        dialog = dialog.set_directory(directory);
    }
    if let Some(file_name) = &request.default_file_name {
        dialog = dialog.set_file_name(file_name);
    }
    if !request.title.is_empty() {
        dialog = dialog.set_title(&request.title);
    }
    // The comdlg32 parse already kept only simple `*.ext` globs; rfd wants bare
    // extensions ("txt"), which is what an `NSOpenPanel`'s allowed file types
    // are. A group with no usable extension was dropped upstream.
    for filter in &request.filters {
        let extensions: Vec<String> = filter
            .patterns
            .iter()
            .filter_map(|pattern| pattern.strip_prefix("*.").map(str::to_owned))
            .collect();
        if !extensions.is_empty() {
            dialog = dialog.add_filter(&filter.name, &extensions);
        }
    }

    let picked = if request.is_save {
        // NSSavePanel confirms replacing an existing file natively
        // (`OFN_OVERWRITEPROMPT`), and a save may name a file that does not
        // exist yet.
        dialog.save_file().into_iter().collect::<Vec<_>>()
    } else if request.pick_folders {
        // One folder, even for a caller that allows several: the guest has a
        // single free drive letter to see an outside folder through.
        dialog.pick_folder().into_iter().collect::<Vec<_>>()
    } else if request.allow_multiple {
        // `OFN_ALLOWMULTISELECT`: the guest wants Explorer's multi-NUL form,
        // which the handler builds from however many paths come back.
        dialog.pick_files().unwrap_or_default()
    } else {
        dialog.pick_file().into_iter().collect::<Vec<_>>()
    };

    if picked.is_empty() {
        tracing::info!(save = request.is_save, "native file panel cancelled");
        return None;
    }
    tracing::info!(
        save = request.is_save,
        paths = ?picked,
        "native file panel picked"
    );
    Some(wie_runtime::host::FileDialogPick { host_paths: picked })
}
