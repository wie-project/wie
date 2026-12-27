//! `GuestHandle` window-tree access: hit-testing, capture, and message posting.

use super::menu::{MenuNode, MenuTreeCache, build_menu_tree};
use std::sync::Arc;
use wie_winapi::port::Dimension;
use wie_winapi::port::{Hmenu, Hwnd, WS_DISABLED, WindowFlags};

/// Host-side handle to the WinAPI state for cross-thread access.
///
/// The presenter calls methods on this handle to post messages and read
/// frames.  Posting locks ONLY the dedicated message-queue mutex — never the
/// big `WinApiState` mutex the guest thread holds during API-handler
/// execution — so input events never block on guest work.
#[derive(Clone)]
pub struct GuestHandle {
    pub(super) state: std::sync::Arc<std::sync::Mutex<wie_winapi::port::WinApiState>>,
    pub(super) queue: std::sync::Arc<std::sync::Mutex<wie_winapi::port::MessageQueue>>,
    /// The host-presenter frame channel (ADR-0003): latest-wins frame slot,
    /// spare pool, z/window revision mirrors, presenter timing. Per-frame
    /// reads/writes (`take_frame`, `store_spare_buffer`, `windows_rev`,
    /// `z_snapshot`, `record_present_time`) lock ONLY this — never the big
    /// `WinApiState` mutex the guest thread holds during paint handlers.
    pub(super) present_channel: Arc<wie_winapi::port::PresentChannel>,
    /// Cached menu-bar tree, keyed by the menu handle it was built for.
    ///
    /// `window_menu_items` rebuilds only when `WindowState.menu_dirty` flips
    /// or the first menu-bearing window's handle changes, so the host frame
    /// loop stops reconstructing the tree (and locking the big mutex) on
    /// every frame.
    pub(super) menu_tree_cache: MenuTreeCache,
    /// Shared `shared_winapi` wait accumulators (Task 7) — the presenter
    /// side of the same counters the guest threads write.
    pub(super) lock_wait_stats: Arc<crate::mt_runtime::LockWaitStats>,
}

impl GuestHandle {
    /// Ask the session to stop as though Ctrl+C had arrived.
    ///
    /// Used by a host-initiated stop (`--screenshot-on-frame`): the run must
    /// unwind from inside the pump rather than between quanta, both because a
    /// quantum is millions of instructions long and because unwinding this way
    /// is what prints the profile report from the thread that owns the session.
    pub fn request_profile_stop(&self) {
        wie_winapi::port::request_profile_stop();
    }

    /// Ask the session to end because the host is closing the run (the app or the
    /// window it is showing was quit). Unlike [`Self::request_profile_stop`] this
    /// works with no diagnostics knob armed, and it unwinds the pump within one
    /// API-stop boundary instead of waiting for the GUI loop to regain control.
    pub fn request_host_stop(&self) {
        wie_winapi::port::request_host_stop();
    }
}

/// See [`GuestHandle::text_input`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextInput {
    /// Whether the guest wants an input method; `None` when it never said.
    pub wanted: Option<bool>,
    /// The text caret, `(x, y, height)` in the client area of the top-level window.
    pub caret: Option<(i32, i32, i32)>,
}

/// The windows a quit closes: the visible ones with a frame, without the dialogs
/// and palettes that follow their owner. While a dialog keeps the others
/// disabled, the dialog; when nothing takes input, all the same the others.
fn to_close(windows: &[wie_winapi::port::MirrorWindow]) -> Vec<u64> {
    let framed = |style| {
        let frame = wie_winapi::port::FrameStyle::from_guest_style(style);
        frame.decorated || frame.resizable
    };
    let shown = windows
        .iter()
        .filter(|w| w.parent == Hwnd::NULL && w.visible && framed(w.style));
    let pick = |owned: bool, enabled: bool| -> Vec<u64> {
        let mut found = shown
            .clone()
            .filter(|w| w.owned == owned)
            .collect::<Vec<_>>();
        found.retain(|w| !enabled || w.style & WS_DISABLED == 0);
        found.iter().map(|w| w.handle.as_u64()).collect()
    };
    [(false, true), (true, true), (false, false)]
        .into_iter()
        .map(|(owned, enabled)| pick(owned, enabled))
        .find(|found| !found.is_empty())
        .unwrap_or_default()
}

/// Descend the child hierarchy of `root` with z-order hit-testing: at each
/// level pick the topmost visible child containing `(rel_x, rel_y)`, then
/// recurse into it. Coordinates stay child-relative at every step, so the
/// returned point is relative to the deepest hit window. Returns the root
/// itself (with the given coordinates) when no child contains the point.
///
/// Wave 2 Step 2: runs over the presenter-side window mirror
/// (`present::MirrorWindow`) — never the big `WinApiState` lock.
fn hit_test_subtree(
    windows: &[wie_winapi::port::MirrorWindow],
    mut current: wie_winapi::port::Hwnd,
    mut rel_x: i32,
    mut rel_y: i32,
) -> Option<(u64, u32, u32)> {
    loop {
        let hit = windows.iter().rev().find(|w| {
            w.parent == current
                && w.visible
                // A disabled child leaves the mouse to its parent.
                && w.style & WS_DISABLED == 0
                && rel_x >= w.x
                && rel_y >= w.y
                && rel_x < w.x.saturating_add(w.width)
                && rel_y < w.y.saturating_add(w.height)
        });
        let Some(child) = hit else {
            return Some((current.as_u64(), rel_x.max(0) as u32, rel_y.max(0) as u32));
        };
        current = child.handle;
        rel_x -= child.x;
        rel_y -= child.y;
    }
}

/// The frame of a child window that has a swap chain of its own.
pub struct ChildFrame {
    /// The child window.
    pub hwnd: u64,
    /// Its left edge, in the client area of the top-level window.
    pub x: i32,
    /// Its top edge, in the same space.
    pub y: i32,
    /// Its width.
    pub width: i32,
    /// Its height.
    pub height: i32,
    /// What it last presented.
    pub frame: wie_winapi::port::SurfaceFrame,
}

/// The visible windows below `parent`, back to front, as `(window, x, y)` in the
/// space `(x, y)` is in.
fn visible_descendants(
    windows: &[wie_winapi::port::MirrorWindow],
    parent: wie_winapi::port::Hwnd,
    x: i32,
    y: i32,
    out: &mut Vec<(wie_winapi::port::MirrorWindow, i32, i32)>,
) {
    for window in windows.iter().filter(|w| w.parent == parent && w.visible) {
        let (x, y) = (x.saturating_add(window.x), y.saturating_add(window.y));
        out.push((window.clone(), x, y));
        visible_descendants(windows, window.handle, x, y, out);
    }
}

impl GuestHandle {
    /// The child windows of the top-level `hwnd` that present frames of their
    /// own, back to front. Every other child paints into the top-level's frame.
    #[must_use]
    pub fn child_frames(&self, hwnd: u64) -> Vec<ChildFrame> {
        let mut children = Vec::new();
        self.present_channel.mirror_windows(|windows| {
            visible_descendants(windows, hwnd.into(), 0, 0, &mut children);
        });
        children
            .into_iter()
            .filter_map(|(window, x, y)| {
                let frame = self.present_channel.take_frame(window.handle)?;
                frame.gpu.is_some().then_some(ChildFrame {
                    hwnd: window.handle.as_u64(),
                    x,
                    y,
                    width: window.width,
                    height: window.height,
                    frame,
                })
            })
            .collect()
    }

    /// Acquire the shared WinAPI state lock for a presenter-side access,
    /// timing the wait when runtime profiling is enabled.
    ///
    /// Mirrors the callers' poison policy: a poisoned lock reads as `None`
    /// (fail soft) exactly like the previous `.lock().ok()?` patterns, so
    /// poison behavior is unchanged. Disabled path pays one relaxed atomic
    /// load before the plain lock.
    pub(super) fn lock_state(
        &self,
    ) -> Option<std::sync::MutexGuard<'_, wie_winapi::port::WinApiState>> {
        if !self.lock_wait_stats.enabled() {
            return self.state.lock().ok();
        }
        let t0 = std::time::Instant::now();
        let guard = self.state.lock().ok()?;
        self.lock_wait_stats
            .record_presenter(u64::try_from(t0.elapsed().as_nanos()).unwrap_or(u64::MAX));
        Some(guard)
    }

    /// Take the latest published frame for `hwnd`, if any.
    ///
    /// Channel-only: never touches the big `WinApiState` mutex, so a guest
    /// paint handler or D3D9 draw holding that lock cannot stall the
    /// presenter (and the macOS UI thread) — the whole point of the channel.
    #[must_use]
    pub fn take_frame(&self, hwnd: u64) -> Option<wie_winapi::port::SurfaceFrame> {
        self.present_channel
            .take_frame(wie_winapi::port::Hwnd::from(hwnd))
    }

    /// Take the freshest published frame across every window, if any.
    ///
    /// The capture read: which window published is the guest's business — a
    /// Qt app publishes from a composition chain bound to a window created
    /// long after its first helper windows — so the capture cannot name an
    /// HWND. Channel-only, like [`Self::take_frame`].
    #[must_use]
    pub fn take_latest_frame(&self) -> Option<wie_winapi::port::SurfaceFrame> {
        self.present_channel.take_latest_frame()
    }

    /// Whether at least one frame has been published for `hwnd`.
    #[must_use]
    pub fn has_frame(&self, hwnd: u64) -> bool {
        self.present_channel
            .has_frame(wie_winapi::port::Hwnd::from(hwnd))
    }

    /// Monotonic revision bumped whenever an HWND publishes its first frame.
    #[must_use]
    pub fn first_frame_rev(&self) -> u64 {
        self.present_channel.first_frame_rev()
    }

    /// Total frames published so far, across every window.
    #[must_use]
    pub fn published_frames(&self) -> u64 {
        self.present_channel.published_frames()
    }

    /// Whether `hwnd` is GPU-class — the guest created a D3D9 device or made a
    /// WGL context current on it (see `PresentAccess::mark_gpu_class`).
    ///
    /// Channel-only, like [`Self::windows_rev`]: the presenter asks per redraw
    /// and must never wait on the big `WinApiState` lock a guest handler holds.
    /// The mark is dropped with the window, so a stale handle reads `false`.
    #[must_use]
    pub fn gpu_class(&self, hwnd: u64) -> bool {
        self.present_channel
            .is_gpu_class(wie_winapi::port::Hwnd::from(hwnd))
    }

    /// Whether what is behind `hwnd` shows through its frames.
    #[must_use]
    pub fn is_translucent(&self, hwnd: u64) -> bool {
        self.present_channel
            .is_translucent(wie_winapi::port::Hwnd::from(hwnd))
    }

    pub fn store_spare_buffer(&self, hwnd: u64, buffer: Vec<u32>) {
        self.present_channel
            .store_spare(wie_winapi::port::Hwnd::from(hwnd), buffer);
    }

    /// The EDIT control's caret/selection for `hwnd`: `(caret, sel_start,
    /// sel_end)` in character indices. `None` for a non-EDIT window or an
    /// unseeded control. Read by the GUI micro-tests to observe the caret
    /// after a guest `EM_SETSEL`/`EM_SCROLLCARET`.
    ///
    /// Wave 2 Step 2 note: legitimately still takes the big lock — this is a
    /// TEST-ONLY observation accessor (the selection state lives in the
    /// built-in control records, which have no host-side consumer), so
    /// mirroring it would be pure overhead.
    #[must_use]
    pub fn edit_selection(&self, hwnd: u64) -> Option<(usize, usize, usize)> {
        let state = self.lock_state()?;
        state.try_window_state()?.edit_selection(hwnd)
    }

    /// The control-text buffer of `hwnd` (what `SetWindowText`/`WM_SETTEXT`
    /// maintain for built-in controls). Read by the GUI micro-tests to check
    /// a dialog field's contents.
    ///
    /// Wave 2 Step 2 note: legitimately still takes the big lock — test-only
    /// observation accessor (same reasoning as [`Self::edit_selection`]).
    #[must_use]
    pub fn control_text(&self, hwnd: u64) -> Option<String> {
        let state = self.lock_state()?;
        state
            .try_window_state()?
            .control_text(hwnd)
            .map(str::to_owned)
    }

    /// The text of status-bar part `part` (`SB_SETTEXT`), when `hwnd` is a
    /// STATUSCLASSNAMEW window. Read by the GUI micro-tests to observe the
    /// Ln/Col indicator text after a guest mutation.
    ///
    /// Wave 2 Step 2 note: legitimately still takes the big lock — test-only
    /// observation accessor (same reasoning as [`Self::edit_selection`]).
    #[must_use]
    pub fn status_bar_part_text(&self, hwnd: u64, part: usize) -> Option<String> {
        let state = self.lock_state()?;
        state.try_window_state()?.status_bar_part_text(hwnd, part)
    }

    /// The child control of `dialog` whose id is `id` (`GetDlgItem`'s lookup).
    ///
    /// Read by the GUI micro-tests so a test can find a dialog button by its
    /// `IDOK`/`IDCANCEL` id instead of by a caption the guest localizes. Same
    /// locking note as [`Self::edit_selection`]: test-only observation accessor,
    /// so it takes the big lock rather than mirroring the record.
    #[must_use]
    pub fn dialog_item(&self, dialog: u64, id: u16) -> Option<u64> {
        let state = self.lock_state()?;
        state.try_window_state()?.dialog_child(dialog, id)
    }

    /// Whether frame timing instrumentation is active (lock-free gate).
    #[must_use]
    pub fn frame_timing_enabled(&self) -> bool {
        wie_winapi::port::frame_timing_enabled()
    }

    /// Record one host present (upload + present) wall time (ns).
    /// Channel-only (the internal gate makes this a no-op when timing is
    /// disabled) — never the big lock.
    pub fn record_present_time(&self, ns: u128) {
        if !wie_winapi::port::frame_timing_enabled() {
            return;
        }
        self.present_channel.record_present(ns);
    }

    /// Publish duration of the most recent frame (ns; 0 when timing disabled).
    ///
    /// Wave 2 Step 2 note: legitimately still takes the big `WinApiState`
    /// lock — a diagnostics-only read (profile logging), not on any hot path.
    #[must_use]
    pub fn present_publish_ns_last(&self) -> u128 {
        let Some(state) = self.lock_state() else {
            return 0;
        };
        state.try_present().map_or(0, |p| p.publish_ns_last)
    }

    /// Return the first (and typically only) guest-created window handle.
    ///
    /// Wave 2 Step 2: reads the presenter-side window mirror — never the big
    /// `WinApiState` lock.
    #[must_use]
    pub fn first_guest_window_handle(&self) -> Option<u64> {
        self.present_channel
            .mirror_windows(|windows| windows.first().map(|w| w.handle.as_u64()))
            .flatten()
    }

    /// The top-level guest window a user can actually see, for a host that has
    /// no focus window to address.
    ///
    /// [`Self::first_guest_window_handle`] is *not* that window: SDL creates a
    /// hidden 640x480 input-catcher helper (`SDLHelperWindowInputCatcher`)
    /// before its real window, so "the first window" is a window nothing
    /// reads. The real one is the top-level the guest showed
    /// (`ShowWindow(SW_SHOW)`), which is also the one the presenter draws and
    /// the only one a human could click.
    ///
    /// Windows itself routes keyboard input to the *focus* window, so a caller
    /// with a focus window must use [`Self::focus_window`] instead — this is
    /// the fallback for a driver that has to pick something (the scripted
    /// input driver posting into a guest with no focus, before the guest calls
    /// `SetFocus`). The newest visible top-level wins, because a guest that
    /// shows a second window has moved the user's attention to it.
    ///
    /// Reads the presenter-side window mirror — never the big `WinApiState`
    /// lock.
    #[must_use]
    pub fn visible_top_level_window(&self) -> Option<u64> {
        self.present_channel
            .mirror_windows(|windows| {
                let mut shown = windows
                    .iter()
                    .rev()
                    .filter(|w| w.parent == wie_winapi::port::Hwnd::NULL && w.visible);
                let newest = shown.clone().next();
                // A tooltip or a menu is newer than its window, but not where
                // the attention goes.
                shown
                    .find(|w| {
                        let frame = wie_winapi::port::FrameStyle::from_guest_style(w.style);
                        frame.decorated || frame.resizable
                    })
                    .or(newest)
                    .map(|w| w.handle.as_u64())
            })
            .flatten()
    }

    /// Hit-test a point in the first top-level window's client area.
    ///
    /// Returns `(hwnd, rel_x, rel_y)` for the topmost visible child containing
    /// the point, or the top-level window itself (with client-relative
    /// coordinates) when no child is hit. `None` when no top-level window
    /// exists. The top-level window is the first parentless record (the main
    /// guest window); children are tested in reverse creation order, matching
    /// Windows' z-order hit-testing, and the descent recurses through the
    /// whole child hierarchy — a modal dialog's own controls (buttons, edits)
    /// are children of the dialog, not of the top-level window, so a click on
    /// a dialog button must resolve to the button, not the dialog.
    ///
    /// The GUI presenter uses [`Self::window_at_in`] instead — this roots at
    /// the first parentless record, so it cannot resolve a SECOND top-level's
    /// controls (a dialog presented in its own winit window). Kept for the
    /// headless/screenshot callers.
    ///
    /// Wave 2 Step 2: reads the presenter-side window mirror — never the big
    /// `WinApiState` lock (headless/screenshot callers only; the GUI
    /// presenter uses [`Self::window_at_in`]).
    #[must_use]
    pub fn window_at(&self, x: i32, y: i32) -> Option<(u64, u32, u32)> {
        let (top, result) = self
            .present_channel
            .mirror_windows(|windows| {
                let top = windows
                    .iter()
                    .find(|w| w.parent == wie_winapi::port::Hwnd::NULL)?
                    .handle;
                Some((top, hit_test_subtree(windows, top, x, y)))
            })
            .flatten()?;
        let _ = top;
        result
    }

    /// Hit-test a point in the subtree rooted at `hwnd` (a top-level window).
    ///
    /// Same descent as [`Self::window_at`] (topmost visible child per level,
    /// child-relative coordinates throughout) but rooted at the caller's
    /// window, so a mouse event delivered to a SECOND top-level (a dialog in
    /// its own winit window) resolves that window's own controls instead of
    /// the main window's. Returns `None` when `hwnd` is not a live guest
    /// window (a destroyed handle must not hit-test stale children).
    ///
    /// Wave 2 Step 2: reads the presenter-side window mirror — every mouse
    /// event runs this without ever taking the big `WinApiState` lock.
    #[must_use]
    pub fn window_at_in(&self, hwnd: u64, x: i32, y: i32) -> Option<(u64, u32, u32)> {
        let root = wie_winapi::port::Hwnd::from(hwnd);
        self.present_channel
            .mirror_windows(|windows| {
                windows.iter().find(|w| w.handle == root)?;
                hit_test_subtree(windows, root, x, y)
            })
            .flatten()
    }

    /// Resolve the destination for a mouse message under active capture.
    ///
    /// Returns `(hwnd, rel_x, rel_y)` for the window holding the mouse capture
    /// (SetCapture — a pressed BUTTON captures until its `WM_LBUTTONUP`), with
    /// coordinates relative to that window, or `None` when no window captures
    /// (the caller falls back to hit-testing via [`Self::window_at`]).
    ///
    /// `(x, y)` is in the client area of the top-level `event_hwnd`, which need
    /// not be the one that captures: an open menu captures the mouse while the
    /// pointer is over the window behind it. The result is signed, because a
    /// point left of or above the capturing window is outside it, which is how a
    /// menu knows to close.
    ///
    /// Wave 2 Step 2: reads the presenter-side window mirror — every mouse
    /// event runs this without ever taking the big `WinApiState` lock.
    #[must_use]
    pub fn capture_target(&self, event_hwnd: u64, x: i32, y: i32) -> Option<(u64, i32, i32)> {
        let capture = self.present_channel.mirror_meta()?.1;
        if capture == wie_winapi::port::Hwnd::NULL {
            return None;
        }
        let (event_x, event_y) = self.top_level_origin(event_hwnd).unwrap_or((0, 0));
        self.present_channel
            .mirror_windows(|windows| {
                let mut window = windows.iter().find(|w| w.handle == capture)?;
                let (mut rel_x, mut rel_y) = (x.saturating_add(event_x), y.saturating_add(event_y));
                // Bounded, so a corrupt parent cycle cannot spin the event loop.
                for _ in 0..windows.len() {
                    rel_x = rel_x.saturating_sub(window.x);
                    rel_y = rel_y.saturating_sub(window.y);
                    match windows.iter().find(|w| w.handle == window.parent) {
                        Some(parent) => window = parent,
                        None => break,
                    }
                }
                Some((capture.as_u64(), rel_x, rel_y))
            })
            .flatten()
    }

    /// The visible top-level windows from bottom to top, as `(hwnd, x, y, width,
    /// height)` in guest screen coordinates.
    #[must_use]
    pub fn visible_top_levels(&self) -> Vec<(u64, i32, i32, i32, i32)> {
        let (_, order) = self.present_channel.z_snapshot();
        self.present_channel
            .mirror_windows(|windows| {
                let mut shown: Vec<_> = windows
                    .iter()
                    .filter(|w| w.parent == wie_winapi::port::Hwnd::NULL && w.visible)
                    .map(|w| (w.handle.as_u64(), w.x, w.y, w.width, w.height))
                    .collect();
                shown.sort_by_key(|(hwnd, ..)| order.iter().position(|other| other == hwnd));
                shown
            })
            .unwrap_or_default()
    }

    /// Whether the user may act on `hwnd`: neither it nor a window it is in is
    /// disabled, as a dialog box does to the window it is modal to.
    #[must_use]
    pub fn window_enabled(&self, hwnd: u64) -> bool {
        self.present_channel
            .mirror_windows(|windows| {
                let mut current = wie_winapi::port::Hwnd::from(hwnd);
                while let Some(window) = windows.iter().find(|w| w.handle == current) {
                    if window.style & WS_DISABLED != 0 {
                        return false;
                    }
                    current = window.parent;
                }
                true
            })
            .unwrap_or(true)
    }

    /// The guest's top-level window-SET revision — bumped by every top-level
    /// create/destroy (see [`wie_winapi::present::PresentState::windows_rev`]).
    ///
    /// The Frame handler's reconcile-on-change latch: the winit window
    /// registry is reconciled only when this changes, so an idle repaint of
    /// an unchanged window set skips the enumerate+diff entirely.
    #[must_use]
    pub fn windows_rev(&self) -> u64 {
        self.present_channel.windows_rev()
    }

    /// The guest's top-level z-order revision — bumped by every top-level
    /// create/destroy AND `SetWindowPos` HWND_TOP/HWND_BOTTOM z-change (see
    /// [`wie_winapi::present::PresentState::z_rev`]).
    ///
    /// The Frame handler re-orders its NSWindows only when this changes.
    #[must_use]
    pub fn z_rev(&self) -> u64 {
        self.present_channel.z_rev()
    }

    /// Atomic snapshot of the guest top-level z-order: the revision AND the
    /// ordered list read under ONE lock.
    ///
    /// Separate locked reads (revision, then list) would hand the caller a
    /// fresh revision with a stale list (or the reverse). The Frame handler
    /// uses this combined accessor so the reorder always applies the list the
    /// revision it compared actually describes.
    #[must_use]
    pub fn z_snapshot(&self) -> (u64, Vec<u64>) {
        self.present_channel.z_snapshot()
    }

    /// The top-level (parentless) ancestor of the focused window.
    ///
    /// The window a modal host dialog (the MessageBox bridge) should parent
    /// to: a MessageBox opened while a dialog is focused parents to that
    /// dialog's owner top-level. `None` when nothing is focused — the caller
    /// falls back to the primary window.
    ///
    /// Wave 2 Step 2: reads the presenter-side window mirror (focus handle
    /// from `mirror_meta`, ancestry from the mirrored windows) — never the
    /// big `WinApiState` lock. Called only when a MessageBox opens, so the
    /// mirror is fresh from the last handler's `finish()`.
    #[must_use]
    pub fn focused_top_level(&self) -> Option<u64> {
        let mut current = self.present_channel.mirror_meta()?.0;
        if current == wie_winapi::port::Hwnd::NULL {
            return None;
        }
        self.present_channel
            .mirror_windows(|windows| {
                loop {
                    let window = windows.iter().find(|w| w.handle == current)?;
                    if window.parent == wie_winapi::port::Hwnd::NULL {
                        return Some(current.as_u64());
                    }
                    current = window.parent;
                }
            })
            .flatten()
    }

    /// The window with keyboard focus (what `GetFocus` returns in-guest).
    ///
    /// Reads the presenter-side window mirror — the same channel-only read
    /// every mouse event already runs ([`Self::window_at_in`]) — so the key
    /// handler, the wheel handler, and the raw-input lane resolve focus per
    /// event without ever taking the big `WinApiState` lock a guest handler
    /// holds for its whole duration. Every focus mutation site keeps the
    /// mirror fresh: the dialog/control paths touch the mirror rev (synced at
    /// the `HandlerContext::finish` seam) and the `SetFocus` handler rebuilds
    /// the projection in its own body, so a stale read is bounded by one
    /// in-flight handler — the same cadence the menu-bar mirror accepts.
    /// A poisoned mirror mutex reads as `None` (the caller falls back to the
    /// event window), matching the lock-failure behavior this replaces.
    #[must_use]
    pub fn focus_window(&self) -> Option<u64> {
        let focus = self.present_channel.mirror_meta()?.0;
        (focus != wie_winapi::port::Hwnd::NULL).then_some(focus.as_u64())
    }

    /// Whether `TrackMouseEvent` armed hover/leave tracking for `hwnd`.
    ///
    /// The host forwards `WM_MOUSEHOVER` / `WM_MOUSELEAVE` only for tracked
    /// windows — without a `TrackMouseEvent` call Windows sends neither.
    ///
    /// Wave 2 Step 2: reads the presenter-side window mirror — every mouse
    /// event runs this without ever taking the big `WinApiState` lock. A
    /// poisoned mirror mutex (a panicked syncer) reads as "not tracking",
    /// matching the lock-failure fallback it replaces.
    #[must_use]
    pub fn mouse_tracking(&self, hwnd: u64) -> bool {
        let target = wie_winapi::port::Hwnd::from(hwnd);
        self.present_channel
            .mirror_windows(|windows| {
                windows
                    .iter()
                    .any(|w| w.handle == target && w.mouse_tracking)
            })
            .unwrap_or(false)
    }

    /// The guest window `hwnd`'s Win32 style (`GWL_STYLE`), or `None` when the
    /// mirror no longer holds that window.
    ///
    /// The host mirrors the guest's frame from these bits: `WS_CAPTION` decides
    /// whether the presenter draws native window chrome, `WS_THICKFRAME`
    /// whether the window is user-resizable ([`FrameStyle`]). A borderless
    /// fullscreen guest (SDL's `WS_POPUP` window) must not get a macOS titlebar
    /// over its surface — on Windows it gets no caption at all.
    ///
    /// Channel-only, like [`Self::windows_rev`]: the presenter asks per frame
    /// and must never wait on the big `WinApiState` lock a guest paint handler
    /// is holding.
    ///
    /// [`FrameStyle`]: wie_winapi::port::FrameStyle
    #[must_use]
    pub fn window_style(&self, hwnd: u64) -> Option<u32> {
        let target = wie_winapi::port::Hwnd::from(hwnd);
        self.present_channel.mirror_windows(|windows| {
            windows.iter().find(|w| w.handle == target).map(|w| w.style)
        })?
    }

    /// The frame the host draws for the guest window `hwnd`: what its style asks
    /// for, without the title bar when the guest draws its own. Channel-only.
    #[must_use]
    pub fn window_frame(&self, hwnd: u64) -> Option<wie_winapi::port::FrameStyle> {
        let target = wie_winapi::port::Hwnd::from(hwnd);
        self.present_channel.mirror_windows(|windows| {
            windows.iter().find(|w| w.handle == target).map(|w| {
                let mut frame = wie_winapi::port::FrameStyle::from_guest_style(w.style);
                frame.own_caption = frame.decorated && w.guest_frame;
                frame.decorated &= !w.guest_frame;
                frame
            })
        })?
    }

    /// What the guest asked the title bar of `hwnd` to look like
    /// (`DwmSetWindowAttribute`). Channel-only.
    #[must_use]
    pub fn window_look(&self, hwnd: u64) -> wie_winapi::port::WindowLook {
        self.present_channel.window_look(Hwnd::from(hwnd))
    }

    /// What the input method needs to know while the top-level window `hwnd` has
    /// the focus; `None` while the guest holds the state, so ask again.
    #[must_use]
    pub fn text_input(&self, hwnd: u64) -> Option<TextInput> {
        let (focus, wanted, caret) = {
            let mut state = self.state.try_lock().ok()?;
            let windows = state.window_state();
            let focus = windows.focus_window_handle;
            let caret = windows.ime.caret_in(focus);
            (focus, windows.ime.wanted(focus), caret)
        };
        let caret = caret.and_then(|caret| {
            let top = Hwnd::from(hwnd);
            let (x, y) = self.present_channel.mirror_windows(|windows| {
                let (mut at, mut x, mut y) = (focus, caret.x, caret.y);
                // Bounded, so a corrupt parent cycle cannot spin the event loop.
                for _ in 0..windows.len() {
                    if at == top {
                        return Some((x, y));
                    }
                    let window = windows.iter().find(|window| window.handle == at)?;
                    x = x.saturating_add(window.x);
                    y = y.saturating_add(window.y);
                    at = window.parent;
                }
                None
            })??;
            Some((x, y, caret.height))
        });
        Some(TextInput { wanted, caret })
    }

    /// The caption the guest gave the window `hwnd` last. Channel-only.
    #[must_use]
    pub fn window_title(&self, hwnd: u64) -> Option<String> {
        self.present_channel.mirror_windows(|windows| {
            let mut windows = windows.iter();
            windows
                .find(|w| w.handle == Hwnd::from(hwnd))
                .map(|w| w.title.clone())
        })?
    }

    /// The windows a quit asks to close.
    #[must_use]
    pub fn windows_to_close(&self) -> Vec<u64> {
        self.present_channel
            .mirror_windows(|windows| to_close(windows))
            .unwrap_or_default()
    }

    /// Whether the guest has asked for the host pointer to be hidden — its
    /// `SetCursor(NULL)` (SDL2's hide path) or a negative `ShowCursor`
    /// display count, composed across the guest's threads by the WinAPI side.
    ///
    /// Channel-only, like [`Self::windows_rev`]: reads the presenter-side
    /// window mirror, never the big `WinApiState` lock, so the GUI may ask
    /// once per frame. The presenter still owns the *policy* — it forces the
    /// pointer back when the host window loses focus, because a hidden system
    /// pointer over an unfocused window is a trap on macOS.
    #[must_use]
    pub fn cursor_hidden(&self) -> bool {
        self.present_channel.cursor_hidden()
    }

    /// The `IDC_*` id of the cursor the guest last selected. Channel-only.
    #[must_use]
    pub fn cursor_id(&self) -> u32 {
        self.present_channel.cursor_id()
    }

    /// The picture of the cursor the guest last selected, unless it is one of
    /// the system's. Channel-only.
    #[must_use]
    pub fn cursor_image(&self) -> Option<Arc<wie_winapi::port::Icon>> {
        self.present_channel.cursor_image()
    }

    /// Take what the guest asked of the menu bar and the Dock, oldest first.
    /// Channel-only.
    #[must_use]
    pub fn take_desktop_requests(&self) -> Vec<wie_winapi::port::DesktopRequest> {
        self.present_channel.take_desktop_requests()
    }

    /// Take the guest's pending minimize / maximize / restore requests, oldest
    /// first. Channel-only.
    #[must_use]
    pub fn take_show_requests(&self) -> Vec<(Hwnd, wie_winapi::port::HostShow)> {
        self.present_channel.take_show_requests()
    }

    /// Update one virtual key's pressed state in the guest keyboard-state
    /// array (the 256-byte table `GetKeyState` / `GetAsyncKeyState` /
    /// `IsDialogMessage`'s Shift+Tab read).
    ///
    /// `pressed` sets or clears bit 0x80 (the "key is down" flag) for `vk`.
    ///
    /// Wave 2 Step 2: pushes a `(vk, pressed)` event onto the presenter-side
    /// window mirror — no big `WinApiState` lock here (this runs per key
    /// event on the presenter thread while the guest holds that lock for
    /// whole handler batches). The guest-side readers (`GetKeyState`,
    /// `GetAsyncKeyState`, `GetKeyboardState`, `IsDialogMessage`, EDIT
    /// caret/scroll, accelerator translation) drain the events into the real
    /// `keyboard_state` under the big lock they already hold.
    pub fn set_key_state(&self, vk: u16, pressed: bool) {
        self.present_channel.push_key_write(vk, pressed);
    }

    /// Record the latest host cursor position in guest-logical screen pixels
    /// for the guest's `GetCursorPos` reader.
    ///
    /// Wave 5 (P4): pushes onto the presenter-side window mirror — no big
    /// `WinApiState` lock here (this runs per cursor move on the event-loop
    /// thread). The guest reader copies the latest value out under the big
    /// lock it already holds; the read is a copy, NOT a drain, because
    /// cursor position is level-triggered.
    pub fn set_cursor_pos(&self, x: i32, y: i32) {
        self.present_channel.push_cursor_pos(x, y);
    }

    /// Publish the set of currently pressed mouse buttons as Win32 `MK_*`
    /// bits (`MK_LBUTTON` 0x0001, `MK_RBUTTON` 0x0002, `MK_MBUTTON` 0x0010,
    /// `MK_XBUTTON1` 0x0020, `MK_XBUTTON2` 0x0040) for the DirectInput mouse
    /// report; modifier bits are NOT part of it.
    ///
    /// The whole mask is replaced on every call, so the host passes the set of
    /// buttons it currently holds down (a bit that is missing is a release).
    /// Same seam as [`Self::set_key_state`]: the mirror only, no big
    /// `WinApiState` lock, because this runs per button event on the event-loop
    /// thread while guest handlers hold that lock. The guest reader
    /// (`WinApiState::mouse_buttons`, under the big lock it already holds)
    /// copies the level state out — repeated reads report the same press,
    /// which is what a polled `GetDeviceState` must do.
    pub fn set_mouse_buttons(&self, mk: u16) {
        self.present_channel.push_mouse_buttons(mk);
    }

    /// Accumulate wheel movement for the DirectInput mouse report's relative
    /// `lZ`, in whole notches (positive = away from the user, negative =
    /// toward), horizontally and vertically.
    ///
    /// Notches rather than raw host deltas, because the host has already
    /// accumulated trackpad pixel deltas toward whole notches
    /// (`WieApp::wheel_notches`): pushing raw deltas would let a guest see a
    /// fraction of a notch, which no Windows mouse reports. Mirror-only like
    /// [`Self::set_key_state`] — no big lock. The guest reader
    /// (`WinApiState::drain_wheel_notches`) drains it under the big lock it
    /// already holds, so a polled `lZ` is consumed on read.
    pub fn push_wheel_notches(&self, horizontal: bool, notches: i32) {
        self.present_channel.push_wheel_notches(horizontal, notches);
    }

    /// Guest-logical screen origin of the top-level window owning `hwnd`
    /// (that record's `(x, y)`).
    ///
    /// Wave 5 (P4): `GetCursorPos` reports guest-screen coordinates, so the
    /// host adds the owning top-level's record origin to the
    /// client-relative cursor position before pushing it (see
    /// [`Self::set_cursor_pos`]). Reads the presenter-side window mirror —
    /// never the big `WinApiState` lock. `None` when `hwnd` is not a live
    /// guest window.
    #[must_use]
    pub fn top_level_origin(&self, hwnd: u64) -> Option<(i32, i32)> {
        let start = wie_winapi::port::Hwnd::from(hwnd);
        self.present_channel
            .mirror_windows(|windows| {
                let mut current = start;
                // Ascend the parent chain to the top-level ancestor. The
                // depth is bounded by the record count so a corrupt parent
                // cycle cannot spin the event loop.
                for _ in 0..windows.len().saturating_add(1) {
                    let record = windows.iter().find(|w| w.handle == current)?;
                    if record.parent == wie_winapi::port::Hwnd::NULL {
                        return Some((record.x, record.y));
                    }
                    current = record.parent;
                }
                None
            })
            .flatten()
    }

    /// Return info for the first guest window: (hwnd, title, width, height).
    ///
    /// Wave 2 Step 2: reads the presenter-side window mirror — never the big
    /// `WinApiState` lock.
    #[must_use]
    pub fn first_guest_window_info(&self) -> Option<(u64, String, i32, i32)> {
        self.present_channel
            .mirror_windows(|windows| {
                windows
                    .first()
                    .map(|w| (w.handle.as_u64(), w.title.clone(), w.width, w.height))
            })
            .flatten()
    }

    /// The window whose menu [`Self::window_menu_items`] shows, and that menu:
    /// what a command picked there has to name. The focused window's menu wins; a
    /// child's menu slot holds its child id, so this climbs to its top level first.
    #[must_use]
    pub fn menu_window(&self) -> Option<(u64, u64)> {
        let (focus, _, _) = self.present_channel.mirror_meta()?;
        self.present_channel
            .mirror_windows(|windows| {
                let mut focus_top = focus;
                while let Some(w) = windows.iter().find(|w| w.handle == focus_top)
                    && w.parent != Hwnd::NULL
                {
                    focus_top = w.parent;
                }
                let with_menu = |w: &&wie_winapi::port::MirrorWindow| {
                    w.parent == Hwnd::NULL && w.menu_handle != 0
                };
                windows
                    .iter()
                    .filter(with_menu)
                    .find(|w| w.handle == focus_top)
                    .or_else(|| windows.iter().find(with_menu))
                    .map(|w| (w.handle.as_u64(), w.menu_handle))
            })
            .flatten()
    }

    /// Snapshot of the menu the macOS bar should mirror, as a tree.
    ///
    /// macOS has ONE global menu bar; Windows has one menu per window, so the
    /// bar mirrors the FOCUSED guest window's menu (the dynamic-menu pattern)
    /// — the guest's `SetFocus` state is authoritative, and focus can sit on
    /// a child (an EDIT inside the focused top-level), so the selection
    /// ascends to that child's top-level ancestor, which carries the menu.
    /// Falls back to the first menu-bearing top-level window when nothing is
    /// focused or the focused top-level has no menu (the pre-focus behavior,
    /// e.g. before any window has focus).
    ///
    /// Walks the native `MenuRecord` tree once and caches the result: while
    /// `menu_dirty` is false AND the selected menu handle is unchanged the
    /// cache is returned without touching the menu records.
    ///
    /// Wave 2 Step 2: the fast path checks the presenter-side window mirror
    /// first — when the mirror reports no menu mutation since the last sync
    /// AND the mirror-resolved menu handle matches the cached handle, the
    /// cached tree is returned WITHOUT the big `WinApiState` lock (this runs
    /// per Frame on the presenter thread). Only a cache miss or a dirty
    /// mirror takes the lock to rebuild the tree (then re-syncs the mirror
    /// so the next Frame is clean again). A poisoned mirror mutex falls
    /// through to the locked path. The mirror can be one handler behind
    /// (read racing the mutating handler's `finish()`), so a menu change
    /// lands at most one Frame late — the same cadence the presenter paints
    /// at.
    #[must_use]
    pub fn window_menu_items(&self) -> Arc<Vec<MenuNode>> {
        if let Some((_, _, false)) = self.present_channel.mirror_meta() {
            let resolved = self.menu_window().map(|(_, menu)| Hmenu::from(menu));
            let Some(menu_handle) = resolved else {
                // Mirror-resolved: no menu anywhere — same answer the
                // locked path returns, without the lock.
                return Arc::new(Vec::new());
            };
            let cached = self.menu_tree_cache.read().ok();
            if let Some(cached) = cached
                && let Some((cached_handle, tree)) = cached.as_ref()
                && *cached_handle == menu_handle
            {
                // Cache hit: refcount bump — no per-frame tree deep clone,
                // no big lock.
                return Arc::clone(tree);
            }
        }
        self.window_menu_items_locked()
    }

    /// The locked rebuild path for [`Self::window_menu_items`] — the original
    /// big-lock body, kept for cache misses, dirty mirrors, poisoned mirrors,
    /// and tests that seed state directly.
    fn window_menu_items_locked(&self) -> Arc<Vec<MenuNode>> {
        let Some(mut state) = self.lock_state() else {
            return Arc::new(Vec::new());
        };
        let Some(ws) = state.try_window_state() else {
            return Arc::new(Vec::new());
        };
        // The focused window's menu wins; `menu_handle != 0` alone is NOT a
        // menu — a child window's slot holds its child id — so first ascend
        // to the focus's parentless top-level, then check ITS handle.
        let mut focus_top = ws.focus_window_handle;
        if focus_top != wie_winapi::port::Hwnd::NULL {
            loop {
                let Some(w) = ws.windows.iter().find(|w| w.handle == focus_top) else {
                    focus_top = wie_winapi::port::Hwnd::NULL;
                    break;
                };
                if w.parent_handle == wie_winapi::port::Hwnd::NULL {
                    break;
                }
                focus_top = w.parent_handle;
            }
        }
        let Some(menu_handle) = ws
            .windows
            .iter()
            .find(|w| w.handle == focus_top && w.menu_handle != 0)
            .map(|w| w.menu_handle)
            .or_else(|| {
                ws.windows.iter().find_map(|w| {
                    (w.parent_handle == wie_winapi::port::Hwnd::NULL && w.menu_handle != 0)
                        .then_some(w.menu_handle)
                })
            })
        else {
            return Arc::new(Vec::new());
        };
        // The window record stores the raw u64 handle; the cache is keyed by
        // the typed menu handle so a stale build (different handle) is a
        // compile-time type mismatch, not a silent u64 aliasing.
        let menu_handle = Hmenu::from(menu_handle);
        if !ws.menu_dirty {
            let cached = self.menu_tree_cache.read().ok();
            if let Some(cached) = cached
                && let Some((cached_handle, tree)) = cached.as_ref()
                && *cached_handle == menu_handle
            {
                // Cache hit: refcount bump — no per-frame tree deep clone.
                return Arc::clone(tree);
            }
        }
        let tree = Arc::new(build_menu_tree(&ws.menus, menu_handle.as_u64()));
        if let Ok(mut cache) = self.menu_tree_cache.write() {
            *cache = Some((menu_handle, Arc::clone(&tree)));
        }
        // Re-arm the cache: `menu_dirty` is set by the winapi menu handlers on
        // every mutation (LoadMenu, AppendMenu, EnableMenuItem, ...) but is
        // never cleared there, so WITHOUT this reset every call would bypass
        // the cache and rebuild the tree. That makes the host bar's
        // per-Frame `sync_menu_bar` see spurious content differences whenever
        // the guest touches its menu state (notepad re-enables Find/FindNext
        // on selection changes), triggering a full native-menu teardown +
        // reinstall (`remove_for_nsapp` sets the main menu to None) — which
        // destroys any menu interaction in flight. The tree built here
        // already reflects every mutation that set the flag, so clearing it
        // is exactly the "consumed since last mutation" contract; the next
        // guest mutation re-sets it and the cache correctly invalidates.
        state.window_state().menu_dirty = false;
        // Re-sync the mirror (fresh projection + cleared mirror menu_dirty)
        // so the next per-Frame call takes the lock-free fast path again.
        state.sync_window_mirror();
        tree
    }

    /// Set the host print-operation bridge — called by the gdi32 `EndDoc`
    /// handler (with the completed [`wie_winapi::PrintJobRequest`], pages
    /// moved in) to run the native print pipeline (macOS NSPrintOperation);
    /// the returned success flag becomes the `EndDoc` return value.
    ///
    /// The GUI presenter registers
    /// the native-operation callback here once at startup, and the guest
    /// thread invokes it from the handler. The callback blocks until the
    /// operation finishes (the guest thread parks inside the handler), which
    /// is print semantics. When no bridge is registered the handler keeps the
    /// `WIE_PRINT_TO` BMP oracle, so headless runs and `trace` never block.
    pub fn set_print_job_bridge(&self, cb: wie_winapi::port::PrintJobBridge) {
        if let Some(mut state) = self.lock_state() {
            state.window_state().print_job_bridge = Some(cb);
        }
    }

    /// Set the wake callback — called when a new frame is published.
    pub fn set_wake(&self, cb: wie_winapi::port::WakeCallback) {
        if let Some(mut state) = self.lock_state() {
            state.present().wake = Some(cb);
        }
    }

    /// Enable the D3D9 command-capture pipeline (implementation-plan Wave 2
    /// slice 2): spawns the capture render thread on this session's channel
    /// and flips the capture gate, so `Draw*`/`Clear` handlers record ops
    /// instead of rasterizing inline and `Present` flushes the stream to the
    /// render thread (see `wie_winapi::d3d9::capture` for the op model and
    /// the render-target/depth round-trip protocol).
    ///
    /// Opt-in policy: the GUI host arms this unless `WIE_CAPTURE_STREAM=0` (the default-on flip is `7c08ef3`); headless runs and the micro-suite never call it, and the capture test arms it explicitly.
    ///
    /// `wake` is the frame-arrival callback the render thread fires after a
    /// publish that passes the channel wake gate — the same closure shape
    /// [`Self::set_wake`] registers.
    ///
    /// Keep the returned handle alive for the session's lifetime: dropping
    /// it stops and joins the render thread (its `Drop`). `None` = the
    /// thread could not spawn — the legacy path stays active.
    pub fn enable_capture_stream(
        &self,
        wake: Box<dyn Fn() + Send + 'static>,
    ) -> Option<wie_winapi::port::CaptureStreamerHandle> {
        let streamer =
            wie_winapi::port::spawn_capture_streamer(Arc::clone(&self.present_channel), wake)?;
        // Flip the gate only after the consumer exists.
        self.present_channel.set_capture_enabled(true);
        Some(streamer)
    }

    /// Set the host MessageBox bridge — called by the `MessageBoxA/W`
    /// handlers with `(caption, text, mb_type)`; the returned Win32 id
    /// (IDOK/IDCANCEL/IDYES/IDNO) is returned to the guest.
    ///
    /// Mirrors [`Self::set_wake`]: the GUI presenter registers the native-alert
    /// callback here once at startup. The handlers never invoke it directly —
    /// they return [`wie_winapi::WinApiControlSignal::MessageBoxBridgeRequested`]
    /// and the runtime runs this callback WITHOUT the shared state lock (the
    /// winit event loop needs that lock to service frame events while the
    /// alert is up), then the handler's re-entry returns the chosen id to the
    /// guest. When no bridge is registered the handlers keep the
    /// console-echo + IDOK fallback, so headless runs and `trace` never hang.
    pub fn set_message_box_bridge(&self, cb: wie_winapi::port::MessageBoxBridge) {
        if let Some(mut state) = self.lock_state() {
            state.present().message_box_bridge = Some(cb);
        }
    }

    /// Set the host context menu: it gets the items and a guest screen position,
    /// blocks until the user is done, and returns the command picked.
    pub fn set_popup_menu_bridge(
        &self,
        show: impl Fn(&[MenuNode], (i32, i32)) -> Option<u32> + Send + 'static,
    ) {
        if let Some(mut state) = self.lock_state() {
            state.present().popup_menu_bridge = Some(Box::new(move |request| {
                let items = build_menu_tree(&request.menus, request.menu.as_u64());
                show(&items, request.point)
            }));
        }
    }

    /// Set the host alert for `TaskDialogIndirect`; the same contract as
    /// [`Self::set_message_box_bridge`].
    pub fn set_task_dialog_bridge(&self, cb: wie_winapi::port::TaskDialogBridge) {
        if let Some(mut state) = self.lock_state() {
            state.present().task_dialog_bridge = Some(cb);
        }
    }

    /// Set the host open/save file-panel bridge — called by the `comdlg32`
    /// `GetOpenFileNameA/W` / `GetSaveFileNameA/W` handlers with the parsed
    /// `OPENFILENAME`; the returned pick is written into the guest struct and
    /// becomes the API's TRUE/FALSE.
    ///
    /// Mirrors [`Self::set_message_box_bridge`]: the GUI presenter registers
    /// the native-panel callback here once at startup. The handlers never call
    /// it directly — they return
    /// [`wie_winapi::WinApiControlSignal::FileDialogBridgeRequested`] and the
    /// runtime runs this callback WITHOUT the shared state lock (the winit
    /// event loop needs that lock to service frame events while the panel is
    /// up), then the handler's re-entry writes the pick back. When no bridge is
    /// registered the handlers answer "cancelled" (FALSE,
    /// `CommDlgExtendedError() == 0`), so headless runs and `trace` never hang.
    pub fn set_file_dialog_bridge(&self, cb: wie_winapi::port::FileDialogBridge) {
        if let Some(mut state) = self.lock_state() {
            state.present().file_dialog_bridge = Some(cb);
        }
    }

    /// Store a host-side file drop (winit `DroppedFile`) as the guest drop
    /// list and return the fake `HDROP` the caller posts as the `WM_DROPFILES`
    /// `wParam`.
    ///
    /// Host paths are translated to guest-visible `C:\…` / `D:\…` paths
    /// through the session's volume config ([`wie_winapi::host_path_to_guest`]
    /// — the inverse of the guest → host bottle mapping); a dropped file
    /// outside both volumes is skipped, because the guest filesystem cannot
    /// see it. When NO path maps into a volume the whole drop is skipped —
    /// the function returns 0 and the caller posts no `WM_DROPFILES` (a fake
    /// HDROP over an empty list would make the guest open an empty path).
    /// `point` is the drop point in client coordinates, which the guest
    /// reads back via `DragQueryPoint`.
    #[must_use]
    pub fn set_drop_files(&self, paths: Vec<std::path::PathBuf>, point: (i32, i32)) -> u64 {
        let Some(mut state) = self.lock_state() else {
            return 0;
        };
        let volumes = state.volumes().clone();
        let guest_paths: Vec<String> = paths
            .iter()
            .filter_map(|p| wie_winapi::port::host_path_to_guest(&volumes, p))
            .collect();
        if guest_paths.is_empty() {
            tracing::info!(
                target: "wiegui",
                host_path = %paths.first().map_or("", |p| p.to_str().unwrap_or("<non-utf8>")),
                "drop skipped: no guest volume maps the host path"
            );
            return 0;
        }
        tracing::info!(target: "wiegui", guest_paths = ?guest_paths, "drop stored for WM_DROPFILES");
        state.drag_drop().set_drop(guest_paths, point)
    }

    /// Update the guest-visible window size (host window was resized).
    ///
    /// Updates the `WindowRecord` in place — no allocation.  Uses `try_lock`
    /// so the per-`Resized`-event hot path NEVER blocks on the guest thread
    /// mid-API-call: if the record can't be locked right now, the settled
    /// `WM_SIZE` carries the final size anyway (and the guest's own
    /// `recreate_dib` reads `lParam`, not the record).
    pub fn resize_window(&self, hwnd: Hwnd, size: Dimension) {
        let Ok(mut state) = self.state.try_lock() else {
            return;
        };
        let window_state = state.window_state();
        if let Some(window) = window_state.windows.iter_mut().find(|w| w.handle == hwnd) {
            window.width = size.width;
            window.height = size.height;
            window.client_rect = (0, 0, window.width, window.height);
            // The guest DIB is reallocated ZEROED on resize, so the resized
            // window itself must enter the erase/paint cycle: the class-brush
            // erase fills the reallocated surface before the guest paints.
            // Mirrors the SetWindowPlacement show path (both flags, cb38299) —
            // a bare WM_PAINT leaves the unpainted area black.
            window.invalidate();
            window.flags.insert(WindowFlags::ERASE_BACKGROUND);
        }
        // Invalidate the whole descendant subtree (children, grandchildren —
        // e.g. a dialog's buttons).  A WS_CLIPCHILDREN parent's own repaint is
        // deliberately clipped around its children, so their regions in the
        // reallocated ancestor surface keep stale/zero-padded pixels unless
        // they repaint themselves — in real Windows those pixels persist in
        // the framebuffer; here the surface is rebuilt on resize, so the
        // children must be explicitly repainted via WM_PAINT synthesis.
        let mut descendants: Vec<wie_winapi::port::Hwnd> = Vec::new();
        let mut frontier = vec![hwnd];
        while let Some(parent) = frontier.pop() {
            for w in &window_state.windows {
                if w.parent_handle == parent {
                    descendants.push(w.handle);
                    frontier.push(w.handle);
                }
            }
        }
        for w in window_state.windows.iter_mut() {
            if descendants.contains(&w.handle) {
                w.invalidate();
            }
        }
        // This mutates geometry OUTSIDE any handler's `finish()` (it runs on
        // the presenter thread), so the mirror would go stale with no rev
        // bump to catch it — push the fresh projection now. Rare (per host
        // resize), so the full sync cost is fine.
        state.sync_window_mirror();
    }

    /// Take the pending guest-requested host-window geometry changes:
    /// `(hwnd, (x, y, width, height))`, screen coordinates, at most one per
    /// window.
    ///
    /// Takes the big `WinApiState` lock: this consumes, which the read-only
    /// mirror cannot express, and it runs once per wake, not per frame.
    #[must_use]
    pub fn take_host_geometry_requests(&self) -> Vec<(u64, wie_winapi::port::HostRect)> {
        self.lock_state()
            .map(|mut state| core::mem::take(&mut state.window_state().host_geometry_requests))
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests;
