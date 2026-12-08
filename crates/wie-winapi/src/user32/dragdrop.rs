//! Shell drag-drop support: the host-held drop list behind `WM_DROPFILES`.
//!
//! The winit file-drop event (host thread) stores the dropped paths + drop
//! point here through `WinApiState::drag_drop` and posts `WM_DROPFILES` with
//! the fake `HDROP` as `wParam`. The list is single-slot: a new drop replaces
//! the previous one.
//!
//! WIE used to serve `DragQueryFileA/W`, `DragQueryPoint` and `DragFinish`
//! itself, reading this list back. Those exports belong to Wine's
//! `shell32.dll` now, which the guest loads as a PE module, so the host
//! handlers are gone with the builtin shell module.

/// The fake `HDROP` the host passes as the `WM_DROPFILES` `wParam`.
///
/// A single constant is enough: the drop list is single-slot, so any non-NULL
/// handle names the current list and `DragFinish` clears it. Kept in the
/// reserved `0x6600_00xx` fake-handle range (unused by icon/cursor/monitor).
pub const FAKE_HDROP: u64 = 0x0000_0000_6600_00D0;

/// Host drop list for the current `WM_DROPFILES` (Task 5.2).
///
/// Lives in a [`DllStateMap`](crate::DllStateMap) slot so the host winit thread
/// fills it (via `WinApiState::drag_drop`) before it posts `WM_DROPFILES` with
/// [`FAKE_HDROP`] as `wParam`. The `DragQueryFile*` / `DragQueryPoint` /
/// `DragFinish` exports that used to read it back are Wine's `shell32.dll`
/// now, so a guest that calls them reaches Wine's own `HDROP` and never this
/// list — see `docs/missing-winapi-handlers.md`.
#[derive(Debug, Clone, Default)]
pub struct DragDropState {
    /// Guest-visible paths (`C:\…` / `D:\…`) of the current drop.
    files: Vec<String>,
    /// Drop point in the target window's client coordinates — the value
    /// `DragQueryPoint` returns.
    point: (i32, i32),
}

impl DragDropState {
    /// Replace the drop list with `files` (guest paths) and the drop `point`.
    pub fn set_drop(&mut self, files: Vec<String>, point: (i32, i32)) {
        self.files = files;
        self.point = point;
    }

    /// The guest-visible paths of the current drop.
    #[must_use]
    pub fn files(&self) -> &[String] {
        &self.files
    }

    /// The drop point in client coordinates.
    #[must_use]
    pub fn point(&self) -> (i32, i32) {
        self.point
    }

    /// Clear the list (`DragFinish` — the drop is consumed).
    pub fn clear(&mut self) {
        self.files.clear();
        self.point = (0, 0);
    }
}
