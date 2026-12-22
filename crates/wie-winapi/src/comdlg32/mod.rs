//! Host handlers for `comdlg32.dll`'s open/save file dialogs.
//!
//! # Why `comdlg32` is a guest module with host exports
//!
//! `comdlg32.dll` itself is Wine's PE build (it loads from `guest-dlls/wine`,
//! `is_winapi_library` says no), so `ChooseFont`, `ChooseColor`, `PrintDlg`,
//! `FindText` and everything else it exports runs as guest code that builds its
//! dialogs through `CreateDialogIndirectParamW` — the same dialog machinery
//! every other guest dialog uses. That is correct for the panels whose controls
//! the guest paints itself.
//!
//! The open/save panels are the exception, for the same reason
//! `MessageBoxA/W` is: the OS-equivalent on macOS is an `NSOpenPanel` /
//! `NSSavePanel`, not a guest-painted window. So this module takes exactly
//! those exports — [`EXPORTS`] — through the [`crate::host_exports`] seam (the
//! same seam that serves SDL2's pixel movers), which points the guest's static
//! imports and `GetProcAddress` at the host handlers while every other export
//! of the module keeps resolving to the module's own code.
//!
//! # Two entries, like MessageBox
//!
//! A file dialog is a modal session: the guest thread parks on the host bridge
//! (the panel runs on the main thread) and the result is written back into the
//! guest's `OPENFILENAME`. The handler therefore runs in two entries around the
//! bridge — see [`file::handle_get_open_file_name_w`] — and the modal frame is
//! opened on the first entry and finished on the re-entry, exactly as
//! [`NativePanelCtx`](crate::user32::dialog::NativePanelCtx) describes.
//!
//! # `CommDlgExtendedError`
//!
//! Served here too, because the host handler is what raises the extended
//! errors (`FNERR_BUFFERTOOSMALL`, `FNERR_INVALIDFILENAME`). Without the
//! override the guest's `CommDlgExtendedError` call would read Wine's own
//! error slot and report 0 for a call this module failed.

pub(crate) mod file;
pub(crate) mod item_dialog;

use anyhow::Result;

use crate::{HandlerContext, WinApiHandlerResult};

// `CommDlgExtendedError` codes (`commdlg.h`). Only the two this bridge raises
// are named; `CDERR_NONE` is the documented "the user cancelled" value.
/// No extended error — the dialog was cancelled, not failed.
pub(crate) const CDERR_NONE: u32 = 0x0000;
/// `FNERR_INVALIDFILENAME`: the pick exists but cannot be served (an out-of-
/// volume Open pick of a missing file).
pub(crate) const FNERR_INVALIDFILENAME: u32 = 0x1003;
/// `FNERR_BUFFERTOOSMALL`: `lpstrFile`/`nMaxFile` cannot hold the selection.
pub(crate) const FNERR_BUFFERTOOSMALL: u32 = 0x3003;

// `OPENFILENAME.Flags` bits the bridge acts on (`commdlg.h`).
//
// `OFN_FILEMUSTEXIST` and `OFN_OVERWRITEPROMPT` need no handling here: the
// native panels enforce both themselves — `NSOpenPanel` only ever returns
// existing files, and `NSSavePanel` asks before replacing one.
/// Let the user select more than one file (Explorer's multi-NUL result form).
pub(crate) const OFN_ALLOWMULTISELECT: u32 = 0x0000_0200;

/// The guest module these handlers belong to.
const LIBRARY: &str = "comdlg32.dll";

/// The exports of [`LIBRARY`] that run on the host.
///
/// An export must be listed here to be intercepted, and must have a
/// [`dispatch`] arm to be answered — a served name without an arm would park
/// the guest on a host handler that then reports "unsupported", which is worse
/// than letting the module's own code run.
pub(crate) const EXPORTS: &[&str] = &[
    "GetOpenFileNameA",
    "GetOpenFileNameW",
    "GetSaveFileNameA",
    "GetSaveFileNameW",
    "CommDlgExtendedError",
    "DllGetClassObject",
];

/// Is `library!name` an export of [`LIBRARY`] that a host handler serves?
#[must_use]
pub(crate) fn is_host_export(library: &str, name: &str) -> bool {
    library.eq_ignore_ascii_case(LIBRARY) && EXPORTS.iter().any(|e| e.eq_ignore_ascii_case(name))
}

/// Dispatch one of [`EXPORTS`]; `Ok(None)` for anything else.
///
/// Hand-kept rather than a `soft_exports!` table because `comdlg32.dll` is not
/// a WinAPI library: the names are served out of a *guest* module, so they must
/// stay out of `names::SOFT_EXPORT_CENSUS` (whose rows are required to classify
/// as WinAPI libraries). Same shape as `crate::sdl2::dispatch`.
pub(crate) fn dispatch(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    let handler: fn(&mut HandlerContext<'_>) -> Result<WinApiHandlerResult> =
        match name.to_ascii_lowercase().as_str() {
            "getopenfilenamea" => file::handle_get_open_file_name_a,
            "getopenfilenamew" => file::handle_get_open_file_name_w,
            "getsavefilenamea" => file::handle_get_save_file_name_a,
            "getsavefilenamew" => file::handle_get_save_file_name_w,
            "commdlgextendederror" => file::handle_comm_dlg_extended_error,
            "dllgetclassobject" => item_dialog::handle_dll_get_class_object,
            _ => return item_dialog::dispatch(ctx, name),
        };
    handler(ctx).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every served name must be dispatchable, and the match must be
    /// case-insensitive in both halves: a name in [`EXPORTS`] without an arm
    /// intercepts a call and then reports "unsupported".
    #[test]
    fn every_served_export_is_dispatchable() {
        for name in EXPORTS {
            assert!(is_host_export(LIBRARY, name), "{name} must be served");
            assert!(
                is_host_export("COMDLG32.DLL", &name.to_lowercase()),
                "{name} must match case-insensitively"
            );
            assert!(
                matches!(
                    name.to_ascii_lowercase().as_str(),
                    "getopenfilenamea"
                        | "getopenfilenamew"
                        | "getsavefilenamea"
                        | "getsavefilenamew"
                        | "commdlgextendederror"
                        | "dllgetclassobject"
                ),
                "{name} has no dispatch arm"
            );
        }
        // The dialogs this module deliberately leaves to Wine's PE code.
        for name in ["ChooseFontW", "ChooseColorA", "PrintDlgW", "FindTextW"] {
            assert!(!is_host_export(LIBRARY, name), "{name} stays guest code");
        }
        assert!(!is_host_export("comctl32.dll", "GetOpenFileNameA"));
    }
}
