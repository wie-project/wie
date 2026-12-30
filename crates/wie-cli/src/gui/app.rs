//! Winit application handler — displays the guest windows and forwards input.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use wie_runtime::GuestHandle;
use wie_runtime::MenuNode;
use wie_runtime::RuntimeSession;
use wie_runtime::host::{
    Dimension, DisplayMetrics, FrameStyle, HOST_GEOMETRY_WPARAM, HostShow, Hwnd,
    MessageQueueIdlePolicy, Monitor, WindowLook, host_scale, rect_of,
};
use wie_runtime::{GuiControl, GuiOutcome, run_windowed};

use winit::application::ApplicationHandler;
use winit::dpi::{LogicalPosition, LogicalSize};
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::window::{Cursor, CursorIcon, Window, WindowId};

use crate::gui::input;
#[cfg(target_os = "macos")]
use crate::gui::menu_bar;

/// The `ApplicationHandler::window_event` body (input translation + the
/// per-window present/resize dispatch) lives in this submodule — see
/// [`input_events::dispatch_window_event`].
#[cfg(target_os = "macos")]
mod chrome;
#[cfg(target_os = "macos")]
mod desktop;
mod input_events;
/// Native-alert helpers for the macOS MessageBox bridge (Win32 MB_*/ID*
/// mapping, parent-window resolution, the no-parent NSAlert fallback).
mod native_dialog;
mod processes;
#[cfg(target_os = "macos")]
mod text_input;

#[cfg(target_os = "macos")]
pub(crate) use chrome::{on_menu_tracking, pop_up_menu};
#[cfg(target_os = "macos")]
use native_dialog::show_ns_alert;
#[cfg(target_os = "macos")]
use native_dialog::{fill_screen, order_window_front};
pub(crate) use processes::FrontHandle;
use processes::{ChildEvent, GuestApps};

/// What an input script does to the main host window: the changes a user or the
/// window manager makes, without a real pointer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptWindow {
    /// This LOGICAL inner size.
    Resize { width: u32, height: u32 },
    /// This LOGICAL screen position.
    MoveTo { x: u32, y: u32 },
    /// Back from the Dock.
    Restore,
}

/// Custom events from the guest thread to the host event loop.
///
/// Named by the [`menu_bar`] module in its event-loop proxy.
pub enum WieEvent {
    /// macOS went light or dark.
    ColorsChanged,
    /// A display was added, removed or changed.
    DisplaysChanged,
    /// Text that comes from no key (the emoji panel, the accent menu), and how
    /// many typed characters it replaces.
    Typed {
        text: String,
        replace: usize,
    },
    /// A frame was published and the wake callback fired. `published_at` is
    /// the wake timestamp — the event loop measures wake→redraw latency.
    Frame {
        published_at: Instant,
    },
    GuestExited {
        #[allow(dead_code)]
        code: i32,
    },
    /// Ctrl+C under `WIE_RUNTIME_PROFILE` stopped the guest thread cleanly:
    /// the profile report is already printed (the guest thread owns the
    /// session); the loop exits so the CLI can report status 130.
    HostInterrupt,
    /// The runtime stopped the guest on an error (emulation fault, unsupported
    /// API). The loop exits and `run_gui_windowed` returns the reason as an
    /// error, so the CLI exits non-zero instead of reporting success.
    GuestFailed(String),
    /// Something about a process the guest started.
    Child {
        pid: u32,
        event: ChildEvent,
    },
    /// An input-script step that acts on the main host window itself.
    ScriptWindow(ScriptWindow),
    /// The user wants to quit: ⌘Q, the Dock, a logout.
    Quit,
    /// They gave up on a program that does not answer, or did not.
    ForceQuit,
    KeepWaiting,
    /// A macOS menu-bar item was clicked; the muda event carries the guest
    /// menu item id as a string-form [`muda::MenuId`].
    #[cfg(target_os = "macos")]
    MenuEvent(muda::MenuEvent),
}

impl WieApp {
    fn new(
        handle: GuestHandle,
        window_slots: ParentWindowSlots,
        identity: crate::gui::identity::GuiIdentity,
        desktop: DisplayMetrics,
        scripted: bool,
    ) -> Self {
        Self {
            handle: Some(handle),
            capture_stop: false,
            windows: WindowRegistry::new(),
            primary_hwnd: None,
            window_slots,
            last_windows_rev: None,
            menu_bar_hidden: false,
            #[cfg(target_os = "macos")]
            last_z_rev: None,
            mouse_buttons: 0,
            cursor_pos: (0.0, 0.0),
            drop: None,
            text_input: text_input::TextInputState::default(),
            window_move: None,
            cursor_target: None,
            focused_window: None,
            guest_cursor: None,
            held_keys: Vec::new(),
            scripted,
            wheel_accum_x: 0.0,
            wheel_accum_y: 0.0,
            wheel_fine_x: 0.0,
            wheel_fine_y: 0.0,
            last_left_press: None,
            last_raw_cursor: None,
            modifiers: winit::keyboard::ModifiersState::default(),
            #[cfg(target_os = "macos")]
            last_menu_items: Arc::new(Vec::new()),
            #[cfg(target_os = "macos")]
            menu_bar_installed: false,
            owns_menu_bar: true,
            identity,
            host_interrupt_exit: false,
            guest_failure: None,
            quit_requested: false,
            capture: None,
            desktop,
        }
    }

    /// Redraw the windows whose parked present is due; the next one's time.
    fn rearm_parked_presents(&mut self) -> Option<Instant> {
        // Re-arm parked presents. A frame whose present was `NotDrawn` and
        // whose retry bound is spent stays parked (no follow-up wake for a
        // single-publish flow); when its deadline passes, re-request the
        // redraw. Bounded: at most one wakeup per retry cadence per parked
        // window, and it stops the moment the frame draws.
        let now = Instant::now();
        let mut earliest_retry: Option<Instant> = None;
        for rt in self.windows.values_mut() {
            let Some(at) = rt.retry_at else {
                continue;
            };
            if at <= now {
                rt.retry_at = None;
                rt.window.request_redraw();
            } else {
                earliest_retry = Some(earliest_retry.map_or(at, |e| e.min(at)));
            }
        }
        earliest_retry
    }

    /// Ask every window to close, the way its close button does. The mark behind
    /// those messages tells when the guest got to them.
    fn ask_to_close(&self) {
        let Some(handle) = self.handle.as_ref() else {
            return;
        };
        let windows = handle.windows_to_close();
        for &hwnd in &windows {
            handle.post_message(hwnd, input::WM_CLOSE, 0, 0);
        }
        if let Some(&hwnd) = windows.first() {
            handle.post_message(hwnd, input::WM_NULL, QUIT_MARK, 0);
        }
    }

    /// Whether the guest has taken what [`Self::ask_to_close`] sent.
    fn has_answered(&self) -> bool {
        let queued = |handle: &GuestHandle| handle.is_queued(input::WM_NULL, QUIT_MARK);
        !self.handle.as_ref().is_some_and(queued)
    }

    fn has_windows(&self) -> bool {
        let handle = self.handle.as_ref();
        handle.is_some_and(|handle| !handle.windows_to_close().is_empty())
    }

    /// Stop the guest where it is.
    fn stop(&mut self) {
        tracing::info!(target: "wiegui", "quit: stopping the session");
        self.quit_requested = true;
        self.hide_windows();
        if let Some(handle) = self.handle.as_ref() {
            handle.request_host_stop();
        }
    }

    /// The windows of a program that is being stopped.
    fn hide_windows(&self) {
        for rt in self.windows.values() {
            rt.window.set_visible(false);
        }
    }

    /// The process ended while one it started goes on.
    fn end(&mut self) {
        self.handle = None;
        self.windows.clear();
        self.primary_hwnd = None;
        self.focused_window = None;
        if let Ok(mut slots) = self.window_slots.lock() {
            slots.clear();
        }
        self.sync_menu_bar_visibility();
    }

    /// Win32 MK_* flags for mouse-message wParam: pressed buttons plus
    /// held Shift/Ctrl (Windows sends these to let apps interpret clicks).
    fn mouse_key_flags(&self) -> u16 {
        let mut mk = self.mouse_buttons;
        if self.modifiers.shift_key() {
            mk |= input::MK_SHIFT;
        }
        if self.modifiers.control_key() || self.modifiers.super_key() {
            mk |= input::MK_CONTROL;
        }
        mk
    }

    /// The window under the cursor and its client-relative coordinates, for a
    /// mouse event delivered to `event_hwnd` (the guest HWND of the winit
    /// window the event arrived on).
    ///
    /// A window holding the mouse capture (SetCapture — a pressed BUTTON
    /// captures while down) receives every mouse message instead of the
    /// hit-tested child, matching Windows; capture is desktop-global, so the
    /// capture path runs first regardless of which top-level the event
    /// arrived on. Without capture, the hit-test descends the EVENT window's
    /// own subtree via `window_at_in` — a second top-level (a dialog in its
    /// own winit window) must resolve its own controls, not the main
    /// window's. Falls back to the primary window at (0, 0) when the guest
    /// tree yields nothing (no visible window under the cursor). `sf` is the
    /// event window's device scale factor: winit reports PHYSICAL pixels, the
    /// guest hit-test expects LOGICAL 96-DPI client pixels.
    fn mouse_target(&self, handle: &GuestHandle, event_hwnd: u64, sf: f64) -> (u64, i32, i32) {
        let (cx, cy) = self.cursor_pos;
        let (x, y) = (
            input::physical_to_logical(cx.max(0.0), sf) as i32,
            input::physical_to_logical(cy.max(0.0), sf) as i32,
        );
        if let Some(target) = handle.capture_target(event_hwnd, x, y) {
            return target;
        }
        handle.window_at_in(event_hwnd, x, y).map_or(
            (self.primary_hwnd.map_or(0, |h| h.as_u64()), 0, 0),
            |(hwnd, rx, ry)| (hwnd, rx as i32, ry as i32),
        )
    }

    /// The last cursor position as integer client coordinates in LOGICAL
    /// 96-DPI pixels (for MSG.pt).
    fn cursor_pos_i32(&self) -> (i32, i32) {
        let scale_factor = self.scale_factor();
        (
            input::physical_to_logical(self.cursor_pos.0.max(0.0), scale_factor) as i32,
            input::physical_to_logical(self.cursor_pos.1.max(0.0), scale_factor) as i32,
        )
    }

    /// Tell the guest about the files dropped since the last call. Files the
    /// guest cannot reach are left out, and a drop of only such files is ignored.
    fn flush_drop(&mut self) {
        let (Some(handle), Some((hwnd, (x, y), paths))) = (&self.handle, self.drop.take()) else {
            return;
        };
        let count = paths.len();
        let hdrop = handle.set_drop_files(paths, (x, y));
        tracing::info!(target: "wiegui", count, "drop: mapped to hdrop=0x{hdrop:x}");
        if hdrop != 0 {
            let at = input::make_lparam(x.max(0) as u16, y.max(0) as u16);
            handle.post_message(hwnd, input::WM_DROPFILES, hdrop, at);
        }
    }

    /// Rebuilds the macOS menu bar when the focused guest window's menu
    /// changed.
    ///
    /// The bar mirrors the FOCUSED guest window's menu (macOS has one global
    /// bar; Windows has one per window) — `window_menu_items` resolves the
    /// focus. Runs once per `Frame` and as a best-effort immediate attempt on
    /// winit `Focused(true)`; the cheap `Vec` compare skips the AppKit work
    /// unless the menu actually changed. Clicks are forwarded back through
    /// the event-loop proxy by [`MacMenuBar`] as [`WieEvent::MenuEvent`] so
    /// the guest mutation (`WM_COMMAND`) always happens on this thread.
    #[cfg(target_os = "macos")]
    fn sync_menu_bar(&mut self) {
        let Some(handle) = self.handle.as_ref().filter(|_| self.owns_menu_bar) else {
            return;
        };
        let items = handle.window_menu_items();
        // The FIRST sync must install the bar even when the guest has no menus at
        // all (an empty list compares equal to the empty cache): the host's own
        // Quit item lives in that bar, and without it Cmd+Q is unbound — the app
        // then runs until the guest quits by itself, which is the "sometimes it
        // stops after a while" this fixes.
        if !should_rebuild_menu_bar(self.menu_bar_installed, &items, &self.last_menu_items) {
            return;
        }
        tracing::debug!("menu items: {:?}", items);
        let name = &self.identity.name;
        // A menu the user has open is left alone; the next frame tries again.
        if menu_bar::show(name, handle, &items, !self.menu_bar_installed) {
            self.last_menu_items = items;
            self.menu_bar_installed = true;
        }
    }

    /// Mirror the guest's top-level z-order into the host NSWindows.
    ///
    /// Gated on the guest z-order revision ([`GuestHandle::z_rev`]): a change
    /// (top-level create/destroy, `SetWindowPos` HWND_TOP/HWND_BOTTOM)
    /// re-applies the stacking; idle frames skip the AppKit work. The
    /// revision is stored BEFORE the reorder so a partially-applied pass is
    /// not retried — the next z-change re-applies the full order anyway.
    #[cfg(target_os = "macos")]
    fn sync_window_z_order(&mut self) {
        let Some(handle) = self.handle.as_ref() else {
            return;
        };
        // The revision AND the ordered list come from ONE locked snapshot —
        // two separate reads could hand a fresh revision with a stale list if
        // a guest z-change landed between them.
        let (rev, order) = handle.z_snapshot();
        if self.last_z_rev == Some(rev) {
            return;
        }
        self.last_z_rev = Some(rev);
        // orderFront brings each window to the FRONT, so applying it in
        // back-to-front order stacks them exactly like the guest (the last
        // element ends up topmost). Windows without a host entry (top-levels
        // created through the dialog-template path, which the reconcile
        // creates but this list does not carry) are skipped — a documented
        // limitation of the minimal z-order model.
        for hwnd in order {
            let Some(window) = self
                .windows
                .values()
                .find(|rt| rt.shown && rt.hwnd.as_u64() == hwnd)
                .map(|rt| Arc::clone(&rt.window))
            else {
                continue;
            };
            // The cloned Arc keeps the winit window (and its NSView, which
            // `order_window_front` dereferences through a raw handle) alive
            // for the whole AppKit call — a guest DestroyWindow racing the
            // reorder can deallocate the host window only when the reconcile
            // drops the last reference, which this clone prevents.
            order_window_front(&window);
        }
    }
    /// Give the host windows the geometry the guest asked for (`SetWindowPos`,
    /// `SetWindowPlacement`).
    ///
    /// Before the first host window exists the requests stay pending. Later, a
    /// request for a window without a host window is dropped: that window is
    /// created with the geometry of its record.
    fn apply_host_geometry(&mut self) {
        let Some(handle) = self.handle.as_ref() else {
            return;
        };
        if self.windows.is_empty() {
            return;
        }
        let requests = handle.take_host_geometry_requests();
        // Into or out of full screen: the frame first, then the menu bar, since
        // AppKit keeps a window below a visible one.
        for &(hwnd, (x, y, width, height)) in &requests {
            let Some((&id, rt)) = self.windows.iter().find(|(_, rt)| rt.hwnd.as_u64() == hwnd)
            else {
                continue;
            };
            let frame = handle.window_frame(hwnd).unwrap_or(rt.frame);
            let (width, height) = (width.unsigned_abs(), height.unsigned_abs());
            let covered = self
                .covered_display(frame, Some((x, y)), width, height)
                .is_some();
            if let Some(rt) = self.windows.get_mut(&id)
                && rt.fullscreen != covered
            {
                rt.fullscreen = covered;
                rt.set_frame(host_frame(frame, covered), rt.look);
            }
        }
        self.sync_menu_bar_visibility();
        for (hwnd, (x, y, width, height)) in requests {
            let Some(rt) = self
                .windows
                .values_mut()
                .find(|rt| rt.hwnd.as_u64() == hwnd)
            else {
                continue;
            };
            let least = least_size(rt.frame);
            // The returned size is informational: the `Resized` event carries
            // the settle.
            let _ = rt
                .window
                .request_inner_size(host_size(width.max(least), height.max(least)));
            rt.origin = place_window(&rt.window, x, y);
        }
    }

    /// Hide the menu bar and the Dock while a window of this guest covers a
    /// display.
    fn sync_menu_bar_visibility(&mut self) {
        let hidden = self.windows.values().any(|rt| rt.fullscreen && rt.shown);
        if hidden != self.menu_bar_hidden {
            self.menu_bar_hidden = hidden;
            hide_menu_bar(hidden);
        }
    }

    /// Apply the show states the guest asked for (`ShowWindow`, the
    /// `WM_SYSCOMMAND` of a custom title bar) to the host windows.
    ///
    /// A request for a window that has no host window yet is dropped: that
    /// window is created at the size of its record, which already is the
    /// maximized one.
    fn apply_show_requests(&mut self) {
        let Some(handle) = self.handle.as_ref() else {
            return;
        };
        for (hwnd, show) in handle.take_show_requests() {
            tracing::info!(target: "wiegui", hwnd = hwnd.as_u64(), ?show, "host window show state");
            let Some((id, rt)) = self.windows.iter_mut().find(|(_, rt)| rt.hwnd == hwnd) else {
                continue;
            };
            match show {
                // A request that comes after the release has nothing to drag.
                HostShow::Moving => {
                    self.window_move = (self.mouse_buttons & input::MK_LBUTTON != 0).then_some(*id);
                }
                HostShow::Minimized => rt.window.set_minimized(true),
                HostShow::Maximized => {
                    rt.window.set_minimized(false);
                    // Out of full screen into a maximized window: it keeps the
                    // menu bar, so it needs its frame first.
                    if rt.fullscreen {
                        rt.fullscreen = false;
                        let frame = handle.window_frame(hwnd.as_u64()).unwrap_or(rt.frame);
                        rt.set_frame(frame, rt.look);
                    }
                    // Not `set_maximized`: AppKit's zoom animation holds the
                    // event loop for half a second.
                    #[cfg(target_os = "macos")]
                    fill_screen(&rt.window);
                    #[cfg(not(target_os = "macos"))]
                    rt.window.set_maximized(true);
                }
                // The rect to go back to follows as a geometry request.
                HostShow::Restored => rt.window.set_minimized(false),
            }
        }
    }

    /// Send `WM_SETCURSOR` for the mouse message about to be posted, the way
    /// Windows does before a client-area mouse message: wParam is the window
    /// the pointer is over, lParam packs `HTCLIENT` in the low word and the
    /// message id in the high word.
    ///
    /// Delivered on every move onto a NEW target and before every button
    /// message — the two occasions Windows re-asks, and the reasons a guest can
    /// select a cursor at all (SDL2's `SetCursor` call sits in its
    /// `WM_SETCURSOR` handler). Skipping it left a guest with no way to hide or
    /// set the pointer.
    fn post_set_cursor(&self, handle: &GuestHandle, target: u64, mouse_message: u32) {
        handle.post_message(
            target,
            input::WM_SETCURSOR,
            target,
            input::make_lparam(input::HTCLIENT, u16::try_from(mouse_message).unwrap_or(0)),
        );
    }

    /// Apply the guest's pointer-visibility wish to the host windows.
    ///
    /// The guest asks for no pointer with `SetCursor(NULL)` (SDL2's hide path
    /// — what DOOM Retro does when a level starts) and restores it with
    /// `SetCursor(hcursor)`; `ShowCursor`'s negative display count composes
    /// into the same flag (see `GuestHandle::cursor_hidden`).
    ///
    /// Only the FOCUSED window is hidden. winit's macOS backend implements
    /// this with a per-view invisible cursor rect, so hiding every window
    /// would hide a pointer the user may be trying to follow into another
    /// window; and an unfocused window's hidden pointer is unrecoverable
    /// without guessing, which is why the sync runs on focus changes too and
    /// drops to "visible" as soon as nothing is focused.
    fn sync_cursor_visibility(&mut self) {
        let guest_hidden = self.handle.as_ref().is_some_and(GuestHandle::cursor_hidden);
        // A closed window takes its focus with it; treat a stale id as no
        // focus rather than keeping a dead window's cursor hidden.
        let focused = self
            .focused_window
            .filter(|id| self.windows.contains_key(id));
        for (id, rt) in self.windows.iter_mut() {
            let hidden = guest_hidden && focused == Some(*id);
            if rt.cursor_hidden == hidden {
                continue;
            }
            rt.cursor_hidden = hidden;
            rt.window.set_cursor_visible(!hidden);
            tracing::debug!(
                target: "wiegui",
                window_id = ?id,
                hwnd = rt.hwnd.as_u64(),
                guest_hidden,
                hidden,
                "host cursor visibility"
            );
        }
    }

    /// Show the pointer the guest selected.
    fn sync_cursor_shape(&mut self, event_loop: &ActiveEventLoop) {
        let Some(handle) = &self.handle else {
            return;
        };
        let shape = match handle.cursor_image() {
            None => Cursor::Icon(cursor_icon(handle.cursor_id())),
            Some(icon) => match &self.guest_cursor {
                Some((known, cursor)) if Arc::ptr_eq(known, &icon) => cursor.clone(),
                _ => {
                    let source = crate::gui::cursor::source(&icon, host_scale());
                    let cursor = source.map_or(Cursor::default(), |source| {
                        Cursor::Custom(event_loop.create_custom_cursor(source))
                    });
                    self.guest_cursor = Some((icon, cursor.clone()));
                    cursor
                }
            },
        };
        for rt in self.windows.values_mut() {
            if rt.cursor_shape != shape {
                rt.cursor_shape = shape.clone();
                rt.window.set_cursor(shape.clone());
                tracing::debug!(target: "wiegui", hwnd = rt.hwnd.as_u64(), ?shape, "host cursor");
            }
        }
    }

    /// Where the display starts that a guest window of this LOGICAL size at
    /// `origin` covers, if it covers one.
    ///
    /// Godot makes its borderless window a little larger than the display.
    fn covered_display(
        &self,
        frame: FrameStyle,
        origin: Option<(i32, i32)>,
        width: u32,
        height: u32,
    ) -> Option<(i32, i32)> {
        let (x, y) = origin.unwrap_or_default();
        let window = rect_of(x, y, width.cast_signed(), height.cast_signed());
        let (left, top, right, bottom) = self.desktop.nearest_monitor(window).1.rect;
        let same_size = width == right.abs_diff(left) && height == bottom.abs_diff(top);
        let contains =
            window.0 <= left && window.1 <= top && window.2 >= right && window.3 >= bottom;
        (same_size || (contains && !frame.is_titled())).then_some((left, top))
    }

    /// Re-apply the guest's window frame (native chrome, resizability) to every
    /// host window whose frame changed since it was created.
    ///
    /// A guest changes its style after creation to switch frames — SDL's
    /// `SDL_SetWindowBordered` / fullscreen toggle goes through
    /// `SetWindowLong(GWL_STYLE)`, and Chromium takes the caption over with
    /// `WM_NCCALCSIZE` — so the pass runs with the other per-frame
    /// host mirrors and only touches the OS when the derived [`FrameStyle`]
    /// differs from the one the window was last built with.
    fn sync_window_decorations(&mut self) {
        let Some(handle) = self.handle.as_ref() else {
            return;
        };
        let mut changed: Vec<(WindowId, FrameStyle, WindowLook)> = Vec::new();
        for (id, rt) in &self.windows {
            let Some(frame) = handle.window_frame(rt.hwnd.as_u64()) else {
                continue;
            };
            let frame = host_frame(frame, rt.fullscreen);
            let look = handle.window_look(rt.hwnd.as_u64());
            if (frame, look) != (rt.frame, rt.look) {
                changed.push((*id, frame, look));
            }
        }
        for (id, frame, look) in changed {
            let Some(rt) = self.windows.get_mut(&id) else {
                continue;
            };
            rt.set_frame(frame, look);
            tracing::debug!(
                target: "wiegui",
                window_id = ?id,
                hwnd = rt.hwnd.as_u64(),
                decorated = frame.decorated,
                resizable = frame.resizable,
                "host window decorations"
            );
        }
    }

    /// Follow the guest's `SetWindowText`: a title names the open document.
    fn sync_titles(&mut self) {
        let Some(handle) = self.handle.as_ref() else {
            return;
        };
        for rt in self.windows.values_mut() {
            let Some(caption) = handle.window_title(rt.hwnd.as_u64()) else {
                continue;
            };
            if caption != rt.caption {
                rt.window.set_title(&self.identity.title_for(&caption));
                rt.caption = caption;
            }
        }
    }

    /// The primary window's device scale factor (physical px per logical
    /// 96-DPI px), defaulting to 1.0 before any winit window exists (no
    /// scaling has happened yet). Mouse/keyboard use the EVENT window's
    /// factor; this remains for the few paths still in primary space (the
    /// drop-point conversion).
    fn scale_factor(&self) -> f64 {
        self.primary_runtime().map_or(1.0, |rt| rt.scale_factor)
    }

    /// The runtime of the primary host window — the first window created,
    /// mirroring the guest's main window. The fallback target when an event's
    /// own window isn't registered (geometry, no-hit mouse fallback).
    fn primary_runtime(&self) -> Option<&WindowRuntime> {
        let hwnd = self.primary_hwnd?;
        self.windows.values().find(|rt| rt.hwnd == hwnd)
    }

    /// Reconcile the host window registry against the guest's top-level
    /// windows: create a winit window for each top-level that has none, and
    /// destroy the winit windows of top-levels the guest no longer has.
    ///
    /// The Frame handler calls this ONLY when the guest window-set revision
    /// changed (the reconcile-on-change latch) — an idle repaint of an
    /// unchanged window set skips the enumerate+diff entirely. On the first
    /// frame this creates the first window from the guest's own title/size
    /// (identical to the pre-registry first-window path); later revision
    /// bumps create windows for newly opened top-levels (dialogs) and
    /// destroy the winit windows of closed ones. Each created window fills
    /// its own parent slot in [`ParentWindowSlots`].
    fn reconcile_windows(&mut self, event_loop: &ActiveEventLoop) {
        let Some(handle) = self.handle.as_ref() else {
            return;
        };
        let top_levels = handle.guest_top_level_windows();
        let live_hwnds: HashMap<u64, ()> =
            top_levels.iter().map(|(hwnd, ..)| (*hwnd, ())).collect();
        // Destroy winit windows for top-levels the guest no longer has.
        // Dropping the last `Arc<Window>` clone closes the winit window
        // (winit 0.30 `Window` drops the underlying window).
        let stale: Vec<WindowId> = self
            .windows
            .iter()
            .filter(|(_, rt)| !live_hwnds.contains_key(&rt.hwnd.as_u64()))
            .map(|(id, _)| *id)
            .collect();
        for id in stale {
            if let Some(rt) = self.windows.remove(&id) {
                // Drain the window's parent slot too — a stale entry would
                // otherwise keep a dead NSWindow alive and hand it to the
                // next native dialog bridge.
                if let Ok(mut slots) = self.window_slots.lock() {
                    slots.remove(&rt.hwnd.as_u64());
                }
                wie_runtime::host::set_native_window(rt.hwnd.as_u64(), None);
                tracing::debug!(
                    target: "wiegui",
                    hwnd = rt.hwnd.as_u64(),
                    "destroyed host window for closed guest top-level"
                );
            }
        }
        if self.windows.is_empty() {
            self.primary_hwnd = None;
        }
        // Follow the guest's ShowWindow. A menu must come back without taking
        // the focus, which `set_visible(true)` would.
        let visible = handle.visible_top_levels();
        let is_visible = |hwnd: u64| visible.iter().any(|(shown, ..)| *shown == hwnd);
        for rt in self.windows.values_mut() {
            let shown = is_visible(rt.hwnd.as_u64());
            if shown == rt.shown {
                continue;
            }
            rt.shown = shown;
            if shown && !rt.frame.is_titled() && !rt.frame.resizable {
                #[cfg(target_os = "macos")]
                order_window_front(&rt.window);
            } else {
                rt.window.set_visible(shown);
            }
        }
        // A destroyed window's hwnd must not stay memoized as "the pointer is
        // over it": the next move would then skip the `WM_SETCURSOR` that tells
        // the guest to pick a cursor again.
        if self
            .cursor_target
            .is_some_and(|hwnd| !live_hwnds.contains_key(&hwnd))
        {
            self.cursor_target = None;
        }
        // Create winit windows for new top-levels, in guest creation order
        // (the top-level snapshot preserves the `windows` record order), so
        // the main window is created first.
        for (hwnd, title, width, height) in top_levels {
            if self.windows.values().any(|rt| rt.hwnd.as_u64() == hwnd) {
                continue;
            }
            // Display a guest top-level window only once it is visible and its
            // first frame is published (e.g. DOOM Retro's splash/menu or SDL's input-catcher
            // helper window that never publishes).
            if !handle.has_frame(hwnd) || !is_visible(hwnd) {
                continue;
            }
            let is_first = self.primary_hwnd.is_none();
            // The guest's own frame: a borderless fullscreen window must not
            // get host chrome over it. The mirror already holds it (the window
            // set changed, so this reconcile runs after the guest created it);
            // an unknown style falls back to a plain captioned window.
            let style = handle.window_style(hwnd).unwrap_or(0);
            let frame = handle
                .window_frame(hwnd)
                .unwrap_or_else(|| FrameStyle::from_guest_style(style));
            let least = least_size(frame);
            let width = u32::try_from(width.max(least)).unwrap_or(1);
            let height = u32::try_from(height.max(least)).unwrap_or(1);
            // A guest window that covers the desktop is a fullscreen surface:
            // host it edge to edge, borderless, at the desktop origin. A
            // decorated window that size cannot fit the screen — AppKit would
            // clamp it and the guest's client would shrink under its feet.
            let origin = handle.top_level_origin(hwnd);
            let covered = self.covered_display(frame, origin, width, height);
            let fullscreen = covered.is_some();
            // Every top-level window presents the executable's own identity:
            // `DOOM Retro — <guest caption>`, or just the name when the guest
            // caption is empty. NOT limited to the first window: SDL opens a
            // helper ("SDLHelperWindowInputCatcher") top-level before the real
            // main window, so "first" is not "main". A caption that already
            // contains the name is left alone by `window_title`, which is what
            // keeps the game's own `DOOM Retro` title unchanged.
            let caption = self.identity.title_for(&title);
            let frame = host_frame(frame, fullscreen);
            // A menu, dropdown or tooltip. Taking the focus from the window it
            // belongs to would make the guest close it again.
            let popup = !is_first && !frame.is_titled() && !fullscreen && !frame.resizable;
            let translucent = handle.is_translucent(hwnd);
            let mut attrs = window_attributes(&caption, width, height, frame)
                .with_active(!popup)
                .with_transparent(translucent);
            // Such a guest draws the shadow itself.
            #[cfg(target_os = "macos")]
            if translucent {
                use winit::platform::macos::WindowAttributesExtMacOS;
                attrs = attrs.with_has_shadow(false);
            }
            // Part of the size winit works out, so it cannot come later.
            #[cfg(target_os = "macos")]
            if frame.own_caption {
                use winit::platform::macos::WindowAttributesExtMacOS;
                attrs = attrs.with_fullsize_content_view(true);
            }
            let Ok(window) = event_loop.create_window(attrs) else {
                tracing::error!(target: "wiegui", "create_window failed for a guest top-level");
                continue;
            };
            let window = Arc::new(window);
            let look = handle.window_look(hwnd);
            #[cfg(target_os = "macos")]
            {
                chrome::round_corners(&window, frame, fullscreen);
                chrome::style_title_bar(&window, frame, look);
            }
            let asked = origin.filter(|&(x, y)| {
                // (0, 0) is also what a guest that did not choose gets, and a
                // window outside the desktop could not be moved back.
                !fullscreen
                    && (!is_first || (x, y) != (0, 0))
                    && self
                        .desktop
                        .shows(rect_of(x, y, width.cast_signed(), height.cast_signed()))
            });
            let origin = match asked {
                Some((x, y)) => place_window(&window, x, y),
                None => client_origin(&window)
                    .filter(|_| !fullscreen)
                    .inspect(|&origin| post_host_move(handle, hwnd, origin)),
            };
            if let Some((x, y)) = covered {
                // Not wherever the window manager would centre a window of
                // this size.
                window.set_outer_position(host_position(x, y));
            }
            // Fill THIS window's parent slot (keyed by its guest HWND) — the
            // native dialog bridges parent their rfd dialogs to the
            // focused/primary window's slot, so every top-level gets one,
            // not just the first.
            if let Ok(mut slots) = self.window_slots.lock() {
                slots.insert(hwnd, window.clone());
            }
            #[cfg(target_os = "macos")]
            wie_runtime::host::set_native_window(
                hwnd,
                native_dialog::ns_window_of(&window).map(|native| native.windowNumber()),
            );
            // winit reports the device scale factor (physical px per logical
            // px); the input and resize paths divide winit's physical
            // coordinates by it.
            let scale_factor = guest_scale_factor(&window);
            if !popup {
                window.focus_window();
            }
            let id = window.id();
            // The caption the native window was created with: the main
            // window's title carries the executable's own name (see
            // `crate::gui::identity`), so this line is the record of what
            // the chrome shows.
            tracing::info!(
                target: "wiegui",
                hwnd,
                title = %caption,
                style = format!("{style:#010x}"),
                decorated = frame.decorated,
                resizable = frame.resizable,
                "created host window"
            );
            let window_runtime = WindowRuntime {
                hwnd: Hwnd::from(hwnd),
                window: window.clone(),
                surface: PresentBackend::init(&window, translucent),
                last_presented: None,
                last_sent_size: None,
                scale_factor,
                shown: true,
                retried_once: false,
                retry_at: None,
                occluded_retries: 0,
                occluded: false,
                cursor_hidden: false,
                cursor_shape: Cursor::default(),
                frame,
                look,
                caption: title,
                fullscreen,
                origin,
            };
            if is_first {
                self.primary_hwnd = Some(window_runtime.hwnd);
                // Re-apply the Dock tile once the first window is on screen:
                // on macOS an unbundled CLI process may only register its Dock
                // tile after launch/first window presentation.
                #[cfg(target_os = "macos")]
                self.identity.apply_dock_icon();
            }
            tracing::debug!(
                target: "wiegui",
                window_id = ?id,
                hwnd = hwnd,
                "created host window for guest top-level"
            );
            self.windows.insert(id, window_runtime);
        }
        self.sync_menu_bar_visibility();
    }
}

/// How often a parked (budget-exhausted, `NotDrawn`) frame is re-armed for a
/// present. A single-wake flow (the status-bar toggle publishes exactly one
/// frame) whose present is lost would otherwise stay parked until the next
/// input event re-publishes — the throttled retry recovers it without a
/// frame-per-mutation storm (at most 10 wakeups/s, only while a frame is
/// unpresented).
const PARKED_RETRY_MS: u64 = 100;
/// Slow re-arm cadence for a present skipped while the window is reported
/// occluded: the fast 100 ms cadence would be a visible spin, and parking
/// entirely (waiting for `Occluded(false)`) can strand a frame published
/// while the window was briefly covered (a menu interaction) when the
/// un-occlusion event never arrives. Bounded to a few tries, then parked.
const OCCLUDED_RETRY_MS: u64 = 1000;
/// How many slow re-arms an occluded window gets before the frame parks.
const OCCLUDED_RETRY_MAX: u8 = 3;

/// Minimum guest window dimension (LOGICAL 96-DPI px): clamps a degenerate or
/// negative rect from `SetWindowPlacement` / the guest top-level records so
/// winit never sees a zero-size window.
const MIN_GUEST_WINDOW_SIZE: i32 = 100;

/// Marks the end of what a quit sent to a guest (`wParam` of a `WM_NULL`).
const QUIT_MARK: u64 = 0x5749_4551;

/// Win32 `WHEEL_DELTA`: the per-notch distance of a mouse-wheel line delta
/// (winit `LineDelta` values are multiples of this).
const WHEEL_DELTA: f32 = 120.0;

/// The host pointer for a guest system cursor (`IDC_*`, winuser.h). Everything
/// unlisted is an arrow.
fn cursor_icon(idc: u32) -> CursorIcon {
    match idc {
        32513 => CursorIcon::Text,
        32514 => CursorIcon::Wait,
        32515 => CursorIcon::Crosshair,
        32642 => CursorIcon::NwseResize,
        32643 => CursorIcon::NeswResize,
        32644 => CursorIcon::EwResize,
        32645 => CursorIcon::NsResize,
        32646 => CursorIcon::Move,
        32648 => CursorIcon::NotAllowed,
        32649 => CursorIcon::Pointer,
        32650 => CursorIcon::Progress,
        32651 => CursorIcon::Help,
        _ => CursorIcon::Default,
    }
}

/// Accumulate a wheel delta and return the whole `unit`s to emit, leaving the
/// fraction in `accumulator` for the next event.
///
/// macOS trackpads deliver pixel deltas far below one notch per event
/// (10–60 px). DirectInput and RawInput report whole notches; the wheel
/// messages carry the fine delta, as from a Windows precision touchpad.
#[must_use]
fn wheel_steps(accumulator: &mut f32, delta: f32, unit: f32) -> i32 {
    *accumulator += delta;
    let steps = (*accumulator / unit) as i32;
    *accumulator -= steps as f32 * unit;
    steps
}

/// Stack size for the guest thread (`thread::Builder::stack_size`). A GUI
/// guest (guest stubs, host-stop handlers, the winit bridge) needs a deep
/// host stack; 8 MiB is the macOS main-thread default.
const GUEST_THREAD_STACK_BYTES: usize = 8 * 1024 * 1024;

/// Per-window host state for one winit window — the payload of each entry in
/// the [`WindowRegistry`]. One entry exists per guest top-level window; the
/// "window exists iff hwnd known" invariant is now a type instead of
/// per-arm checks.
struct WindowRuntime {
    /// Guest HWND this window mirrors.
    hwnd: Hwnd,
    window: Arc<Window>,
    /// Whether the window is on screen, as the guest last asked.
    shown: bool,
    /// The Core Animation present backend, created at window construction.
    surface: Option<PresentBackend>,
    /// Publish generation + window size of the last frame actually presented.
    /// A frame carrying the same generation at the same size is byte-identical
    /// — skip the re-upload. An id (not the pixels Arc) is what makes the skip
    /// possible without pinning a frame buffer; the presented buffer itself is
    /// recycled into the spare pool right after the present.
    last_presented: Option<(u64, u32, u32)>,
    /// The size most recently posted to the guest as WM_SIZE.  Used to skip
    /// repeats (macOS fires trailing `Resized` events after a drag, and each
    /// would re-trigger the guest's expensive DIB recreation at the same
    /// size). Guest sizes are LOGICAL 96-DPI pixels.
    last_sent_size: Option<Dimension>,
    /// The window's device scale factor (physical pixels per logical
    /// 96-DPI pixel), read at creation and refreshed on
    /// `ScaleFactorChanged`.  The guest space is logical; every winit
    /// physical value crossing the window boundary divides by this.
    scale_factor: f64,
    /// Whether the current published frame already consumed its one
    /// immediate present retry. Reset on every publish wake (a new frame
    /// deserves a fresh attempt) and on a Drawn present.
    retried_once: bool,
    /// When a parked (budget-exhausted) frame should next be retried — the
    /// throttled re-arm for SINGLE-wake flows (the status-bar toggle fires
    /// exactly one publish wake; if that one present is `NotDrawn` the frame
    /// parks with no follow-up publish to re-arm it, so the strip stays on
    /// screen until the next input). `about_to_wait` re-requests the redraw
    /// when the deadline passes and clears it on a `Drawn`. Suspended while
    /// the window is occluded (see `occluded`).
    retry_at: Option<Instant>,
    /// Slow-re-arm attempts while occluded (see `OCCLUDED_RETRY_MS`); reset
    /// on a Drawn present or an un-occlusion.
    occluded_retries: u8,
    /// The winit-reported occlusion state (`WindowEvent::Occluded`). While
    /// occluded every surface acquire fails, so the parked-frame re-arm is
    /// throttled to a few slow tries: re-arming at the fast cadence would
    /// spin redraw → NotDrawn → re-arm forever. `Occluded(false)` re-arms by
    /// requesting one redraw instead.
    occluded: bool,
    /// Whether the host pointer is currently hidden over this window — the
    /// last value pushed to `Window::set_cursor_visible`, so the per-frame
    /// sync only touches the OS on a change.
    cursor_hidden: bool,
    /// The pointer shape last pushed to `Window::set_cursor`.
    cursor_shape: Cursor,
    /// The guest frame this window was last built with (decorations +
    /// resizability, from its `GWL_STYLE`). The per-frame sync compares against
    /// it so the OS is only touched when the guest actually changes its style.
    frame: FrameStyle,
    /// How its title bar looks, and the guest caption in it.
    look: WindowLook,
    caption: String,
    /// The guest window covers the whole desktop, so this host window is a
    /// fullscreen surface: borderless, at the desktop origin, sized to the
    /// desktop. Follows the geometry the guest asks for.
    fullscreen: bool,
    /// The position the guest knows: where it last put this window, or was last
    /// told it is. A `Moved` for it is only an echo, and by the time it arrives
    /// the guest may already have moved the window again.
    origin: Option<(i32, i32)>,
}

impl WindowRuntime {
    /// Give the host window another frame around the same client area: for a
    /// guest, a new style alone moves and resizes nothing.
    fn set_frame(&mut self, frame: FrameStyle, look: WindowLook) {
        self.frame = frame;
        self.look = look;
        let size = self.window.inner_size();
        self.window.set_decorations(frame.is_titled());
        self.window.set_resizable(frame.resizable);
        #[cfg(target_os = "macos")]
        {
            chrome::round_corners(&self.window, frame, self.fullscreen);
            chrome::style_title_bar(&self.window, frame, look);
        }
        let _ = self.window.request_inner_size(size);
        if let Some((x, y)) = self.origin {
            self.origin = place_window(&self.window, x, y);
        }
    }
}

/// The frame a host window gets for a guest frame. A fullscreen window is
/// always borderless and non-resizable, whatever its `GWL_STYLE` says: the
/// guest's frame cannot be drawn over a surface that already fills the
/// screen, and a decorated window of that size does not fit it.
fn host_frame(frame: FrameStyle, fullscreen: bool) -> FrameStyle {
    if fullscreen {
        FrameStyle::default()
    } else {
        frame
    }
}

/// Physical pixels per guest pixel. A guest pixel is a point of macOS, unless
/// `WIE_DPI` made it smaller.
fn guest_scale_factor(window: &Window) -> f64 {
    window.scale_factor() / wie_runtime::host::host_scale()
}

/// A guest size, in points.
fn host_size(width: impl Into<f64>, height: impl Into<f64>) -> LogicalSize<f64> {
    let scale = wie_runtime::host::host_scale();
    LogicalSize::new(width.into() / scale, height.into() / scale)
}

/// A guest screen position, in points.
fn host_position(x: impl Into<f64>, y: impl Into<f64>) -> LogicalPosition<f64> {
    let scale = wie_runtime::host::host_scale();
    LogicalPosition::new(x.into() / scale, y.into() / scale)
}

/// The guest's screen position of a host window. A guest record has no caption
/// of its own, so its origin is that of the client area, below a host title bar.
fn client_origin(window: &Window) -> Option<(i32, i32)> {
    let origin = window
        .inner_position()
        .ok()?
        .to_logical::<i32>(guest_scale_factor(window));
    Some((origin.x, origin.y))
}

/// Move the client area of a host window to the guest screen position (x, y),
/// and return that position when it could be asked for.
fn place_window(window: &Window, x: i32, y: i32) -> Option<(i32, i32)> {
    let scale = guest_scale_factor(window);
    let outer = window.outer_position().ok()?.to_logical::<i32>(scale);
    let (inner_x, inner_y) = client_origin(window)?;
    window.set_outer_position(host_position(
        x.saturating_sub(inner_x.saturating_sub(outer.x)),
        y.saturating_sub(inner_y.saturating_sub(outer.y)),
    ));
    Some((x, y))
}

/// Tell the guest where its window is now.
fn post_host_move(handle: &GuestHandle, hwnd: u64, (x, y): (i32, i32)) {
    tracing::debug!(target: "wiegui", hwnd, x, y, "host window moved");
    let lparam = input::make_lparam(x as u16, y as u16);
    handle.post_message(hwnd, input::WM_MOVE, HOST_GEOMETRY_WPARAM, lparam);
}

/// The least width and height of a host window. Only a window with a title bar
/// needs room for it; a tooltip may be a few pixels high.
fn least_size(frame: FrameStyle) -> i32 {
    if frame.is_titled() {
        MIN_GUEST_WINDOW_SIZE
    } else {
        1
    }
}

/// One host winit window per guest top-level window, keyed by winit
/// `WindowId`. Reconciled from the guest on every published frame (see
/// [`WieApp::reconcile_windows`]). A session starts empty — no winit window
/// exists until the first frame — and entries are created/destroyed as the
/// guest opens and closes top-level windows.
type WindowRegistry = HashMap<WindowId, WindowRuntime>;

/// Shared per-top-level parent slot: guest HWND → winit window `Arc`.
///
/// Each `WindowRuntime` entry fills ITS OWN slot (keyed by its guest HWND)
/// at creation; the native dialog bridges (MessageBox, the file panel) read
/// the FOCUSED (or primary) window's entry to parent their rfd dialogs. This
/// kills the first-window specialness — a dialog raised from a second
/// top-level parents to THAT window, not the first one. The map is shared
/// with the guest thread (the bridges run there) but only ever WRITTEN on
/// the event-loop thread, so the mutex is a read-mostly lock.
pub(crate) type ParentWindowSlots = Arc<Mutex<HashMap<u64, Arc<Window>>>>;

/// The present backend for a window, created at window construction: the Core
/// Animation IOSurface layer (see [`crate::gui::present`]). It scales the guest
/// frame to the window itself, and drops the pixel Arc right after the copy so
/// the guest can hand the surface buffer back zero-copy on the next paint. A
/// frame a GPU renderer drew arrives as an IOSurface and is published as it
/// stands.
type PresentBackend = crate::gui::present::PresentBackend;

/// Bounded redraw-retry budget for one window's present loop.
///
/// The delay before the next present attempt after a `NotDrawn` skip, or
/// `None` to park the frame. Pure so the retry policy is unit-testable: the
/// first skip of a frame retries immediately, repeat skips re-arm throttled
/// (fast while visible, slow + capped while occluded), and once the occluded
/// bound is spent the frame parks until `Occluded(false)` or a new publish
/// (a Frame wake resets `retried_once`, granting a fresh immediate attempt).
fn retry_delay(retried_once: bool, occluded: bool, occluded_retries: u8) -> Option<Duration> {
    if !retried_once {
        Some(Duration::ZERO)
    } else if occluded {
        (occluded_retries < OCCLUDED_RETRY_MAX).then(|| Duration::from_millis(OCCLUDED_RETRY_MS))
    } else {
        Some(Duration::from_millis(PARKED_RETRY_MS))
    }
}

impl WindowRuntime {
    /// Schedule the next present attempt after a `NotDrawn` skip — the ONE
    /// place that decides retry timing; `about_to_wait` is the only executor.
    /// See [`retry_delay`] for the policy.
    fn schedule_present_retry(&mut self) {
        match retry_delay(self.retried_once, self.occluded, self.occluded_retries) {
            Some(delay) => {
                self.retried_once = true;
                if self.occluded {
                    self.occluded_retries = self.occluded_retries.saturating_add(1);
                }
                self.retry_at = Some(Instant::now() + delay);
            }
            None => self.retry_at = None,
        }
    }

    /// A frame reached the screen: the next present starts fresh.
    fn note_present_drawn(&mut self) {
        self.retried_once = false;
        self.retry_at = None;
        self.occluded_retries = 0;
    }
}

/// Build the winit window attributes for the guest's first window.
///
/// The guest reports its own pixels ([`host_size`]); winit multiplies the
/// `LogicalSize` by the display's device scale factor, so on a Retina (2×)
/// display the guest's 640×480 window becomes a 1280×960 physical surface.
/// Host window attributes for a guest top-level.
///
/// The frame comes from the guest's own `GWL_STYLE` (`FrameStyle`): Windows
/// draws a caption for `WS_CAPTION` and a resize border for `WS_THICKFRAME`, and
/// a borderless fullscreen guest — SDL's `WS_POPUP` window — gets neither. A
/// macOS window that ignored this would put a title bar and traffic lights over
/// a surface the guest intends to own edge to edge.
fn window_attributes(
    title: &str,
    width: u32,
    height: u32,
    frame: FrameStyle,
) -> winit::window::WindowAttributes {
    Window::default_attributes()
        .with_title(title)
        .with_inner_size(host_size(width, height))
        .with_decorations(frame.is_titled())
        .with_resizable(frame.resizable)
}

/// winit application state: bridges the guest windows to the present backend.
struct WieApp {
    handle: Option<GuestHandle>,
    /// A `--screenshot-on-frame` capture ended this run. The stop itself is
    /// requested through the session (see the capture branch), which unwinds
    /// as `HostInterrupt`; this flag is what keeps that a *normal* end — exit 0
    /// rather than the status 130 a real Ctrl+C reports.
    capture_stop: bool,
    /// One winit window per guest top-level window; [`WindowRegistry`] is
    /// empty until the first frame creates the first window, then reconciled
    /// from the guest on every publish (see [`WieApp::reconcile_windows`]).
    windows: WindowRegistry,
    /// Guest HWND of the primary (first-created) host window — the window
    /// that mirrors the guest's main window. Input events that are not yet
    /// per-window (keyboard, focus, and the mouse hit-test fallback — L2's
    /// input-routing lane) target it.
    primary_hwnd: Option<Hwnd>,
    /// Per-top-level parent slots for the native dialog bridges (see
    /// [`ParentWindowSlots`]); filled at window creation, drained on destroy.
    window_slots: ParentWindowSlots,
    /// Cached `(windows_rev, first_frame_rev)` pair: reconciles only when the
    /// guest window set changes or a window publishes its first frame, so
    /// steady-state repaints skip the enumerate+diff and `WinApiState` lock.
    last_windows_rev: Option<(u64, u64)>,
    /// A fullscreen window of this guest hides the menu bar and the Dock.
    menu_bar_hidden: bool,
    /// Cached guest z-order revision ([`GuestHandle::z_rev`]): a change
    /// re-orders the host NSWindows to mirror the guest stacking.
    #[cfg(target_os = "macos")]
    last_z_rev: Option<u64>,
    /// Currently pressed mouse buttons (MK_* bits) — from MouseInput events.
    mouse_buttons: u16,
    /// Last reported cursor position in client coords (x, y).
    cursor_pos: (f64, f64),
    /// What the macOS input method was told about the focused window.
    text_input: text_input::TextInputState,
    /// The files being dropped: the window, the point in it, the paths.
    drop: Option<(u64, (i32, i32), Vec<std::path::PathBuf>)>,
    /// The window the guest asked to have dragged with the held left button,
    /// until the next pointer move starts the drag.
    window_move: Option<WindowId>,
    /// The guest HWND the last `WM_SETCURSOR` named — the "pointer is over
    /// this window" memo, so a move inside one window does not re-send it
    /// (Windows only re-asks when the pointer changes window or a button goes
    /// down).
    cursor_target: Option<u64>,
    /// The host window with keyboard focus (`winit` `Focused(true)`), if any.
    ///
    /// The guest's "hide the pointer" wish only applies while a host window
    /// owns focus: a hidden system pointer over an unfocused window cannot be
    /// recovered without guessing where it is, so focus loss forces it visible
    /// and focus gain restores the guest's wish (see
    /// [`WieApp::sync_cursor_visibility`]).
    focused_window: Option<WindowId>,
    /// The guest's own cursor last shown, and the pointer made from it.
    guest_cursor: Option<(Arc<wie_runtime::host::Icon>, Cursor)>,
    /// Virtual keys the user holds down, to release them when focus goes away.
    held_keys: Vec<u16>,
    /// An input script drives this run: the user's own mouse, keyboard and app
    /// switches do not reach the guest, so they cannot disturb it.
    scripted: bool,
    /// Residual wheel deltas (x, y) not yet emitted as a whole 120-unit
    /// notch (see [`wheel_steps`]).
    wheel_accum_x: f32,
    wheel_accum_y: f32,
    /// The same for the fine delta of the wheel messages.
    wheel_fine_x: f32,
    wheel_fine_y: f32,
    /// The last left-button press (time, position, target window), for
    /// double-click detection — a second press on the same window within the
    /// time window and slop rectangle posts WM_LBUTTONDBLCLK instead of
    /// WM_LBUTTONDOWN (the message Windows itself would synthesize).
    last_left_press: Option<(Instant, f64, f64, u64)>,
    /// The last cursor position the RawInput lane reported, in client-relative
    /// LOGICAL pixels. A synthesized `RAWMOUSE` movement report is RELATIVE, so
    /// it needs the previous position to state a true delta; `None` before the
    /// first move (that report then carries no movement, which is correct —
    /// there was none to report). See `input_events::dispatch_window_event`.
    last_raw_cursor: Option<(i32, i32)>,
    /// Currently held modifier keys (shift/ctrl/alt) — from ModifiersChanged.
    modifiers: winit::keyboard::ModifiersState,
    /// Menu items the menu bar was last rebuilt with (cheap change check).
    #[cfg(target_os = "macos")]
    last_menu_items: Arc<Vec<MenuNode>>,
    /// `false` until the bar has been installed once. The first install happens
    /// even when the focused guest window has no menu, because the host's Quit
    /// item (Cmd+Q) lives there and must not depend on the guest having menus.
    #[cfg(target_os = "macos")]
    menu_bar_installed: bool,
    /// Whether the menu bar shows this process's menus (see [`processes`]).
    owns_menu_bar: bool,
    /// The executable's own identity (name from its version resource, icon
    /// from its `RT_GROUP_ICON`). The main window's title is prefixed with
    /// the name; the Dock tile is set from the icon in `run_gui_windowed`.
    identity: crate::gui::identity::GuiIdentity,
    /// Set when the guest thread reported a profiling Ctrl+C stop
    /// ([`WieEvent::HostInterrupt`]); read after `run_app` returns to exit
    /// with status 130.
    host_interrupt_exit: bool,
    /// Set by [`WieEvent::GuestFailed`]; returned as an error after `run_app`
    /// so a runtime stop exits non-zero.
    guest_failure: Option<String>,
    /// Set when the host's own **Quit** item (Cmd+Q) ended the run. The session
    /// stop it requests also arrives as [`WieEvent::HostInterrupt`], so this is
    /// what tells a user quit (a normal exit, status 0) from a profiling Ctrl+C
    /// (status 130).
    quit_requested: bool,
    /// `--screenshot-on-frame`: dump the Nth published frame and stop.
    capture: Option<crate::gui::capture::FrameCapture>,
    /// The primary display's LOGICAL size in points — the same geometry the
    /// guest sees from `GetSystemMetrics`/`GetMonitorInfo`, so "this window
    /// covers the desktop" is decided against one shared number.
    desktop: DisplayMetrics,
}

/// Whether the menu bar needs rebuilding for the focused window's menu.
///
/// The rule that matters: the **first** sync always installs the bar, even when the
/// guest has no menus. An empty list compares equal to the initial empty cache, so
/// "only rebuild on change" skipped the first install for exactly the guests that
/// need it most (a game with no menu bar) — and the host's own Quit item (Cmd+Q)
/// lives in that bar, so Cmd+Q stayed unbound and the app ran until the guest quit.
#[cfg(target_os = "macos")]
fn should_rebuild_menu_bar(installed: bool, items: &[MenuNode], last: &[MenuNode]) -> bool {
    !installed || items != last
}

impl ApplicationHandler<WieEvent> for WieApp {
    fn resumed(&mut self, _event_loop: &ActiveEventLoop) {
        // Window is created lazily in the Frame handler with the guest's
        // actual title and size (from CreateWindowExA parameters).
        tracing::debug!("resumed: waiting for guest window");
        // Apply the Dock tile after applicationDidFinishLaunching: (resumed),
        // when macOS has finished registering the unbundled process with Dock.
        #[cfg(target_os = "macos")]
        self.identity.apply_dock_icon();
    }

    fn window_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        if self.scripted {
            match event {
                WindowEvent::Focused(false)
                | WindowEvent::CursorMoved { .. }
                | WindowEvent::CursorLeft { .. }
                | WindowEvent::MouseInput { .. }
                | WindowEvent::MouseWheel { .. }
                | WindowEvent::KeyboardInput { .. } => return,
                // Focus moved between two guest windows.
                WindowEvent::Focused(true) => {
                    if let Some(old) = self.focused_window.filter(|old| *old != window_id) {
                        self.dispatch_window_event(old, WindowEvent::Focused(false));
                    }
                }
                _ => {}
            }
        }
        self.dispatch_window_event(window_id, event);
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: WieEvent) {
        match event {
            WieEvent::Frame { published_at } => {
                // Wake → event-loop latency.
                tracing::debug!(
                    target: "wiegui",
                    wake_to_user_us = u64::try_from(published_at.elapsed().as_micros())
                        .unwrap_or(u64::MAX),
                    "Frame event"
                );
                // Reconcile the host window registry against the guest's
                // top-level windows — but ONLY when the guest window SET
                // changed (the reconcile-on-change latch). The create/destroy
                // handlers bump the revision, so an idle repaint of an
                // unchanged window set skips the enumerate+diff entirely. The
                // first frame always reconciles (the `None` cache) — that is
                // the first-window creation event. The cached value is the
                // rev we COMPARED against, so a create landing between the
                // read and the store is caught by the next frame.
                if let Some(handle) = self.handle.as_ref() {
                    let rev = (handle.windows_rev(), handle.first_frame_rev());
                    if self.last_windows_rev != Some(rev) {
                        self.reconcile_windows(event_loop);
                        self.last_windows_rev = Some(rev);
                    }
                } else {
                    self.reconcile_windows(event_loop);
                }
                // Request a redraw for EVERY publish wake, without the
                // coalescing drop. The flag previously gated the request to
                // the FIRST Frame event of a publish group, which could run
                // BEFORE the group's final publish landed (the guest thread
                // publishes at the idle boundary while the host event loop
                // processes the earlier wake) — the final frame's wake was
                // then coalesced away and the new surface never reached the
                // OS window until the next input ("the status bar persists
                // until a click"). `request_redraw` is cheap and winit
                // coalesces it; each window's RedrawRequested additionally
                // skips via the per-window ptr_eq compare, so a genuinely
                // unchanged frame does no GPU work.
                for rt in self.windows.values_mut() {
                    // A publish wake means a genuinely new frame is in the
                    // slot: the next present starts with a fresh immediate
                    // retry (see `schedule_present_retry`).
                    rt.retried_once = false;
                    rt.window.request_redraw();
                }
                // Minimize / maximize / restore before the geometry: the
                // restore rect arrives as a geometry request.
                self.apply_show_requests();
                // Apply any guest-requested geometry (SetWindowPlacement) to
                // the host window. The winapi handler set a pending request
                // and woke the presenter, so the move lands even without a
                // repaint; a cheap no-op when nothing is pending. Runs on the
                // first frame too — the window was just created above, so a
                // startup restore is applied immediately.
                self.apply_host_geometry();
                // Same seam, host pointer: the guest's SetCursor(NULL) /
                // ShowCursor state reaches winit here. The guest only changes
                // it on a mode change (entering a level, opening a menu), and
                // the per-window cache makes the unchanged case two compares.
                self.sync_cursor_visibility();
                self.sync_cursor_shape(event_loop);
                // Same seam, window chrome: a guest that switched frames with
                // SetWindowLong(GWL_STYLE) gets the host window re-decorated.
                self.sync_window_decorations();
                self.sync_titles();
                #[cfg(target_os = "macos")]
                {
                    // Mirror the guest's z-order (gated on its revision) and
                    // the focused window's menu bar — both cheap no-ops on an
                    // unchanged state.
                    self.sync_window_z_order();
                    self.sync_menu_bar();
                }
            }
            WieEvent::ScriptWindow(change) => {
                if let Some(rt) = self.primary_runtime() {
                    // The result comes back through `Resized` and `Moved`.
                    match change {
                        ScriptWindow::Resize { width, height } => {
                            let _ = rt.window.request_inner_size(host_size(width, height));
                        }
                        ScriptWindow::MoveTo { x, y } => {
                            rt.window.set_outer_position(host_position(x, y));
                        }
                        ScriptWindow::Restore => {
                            rt.window.set_minimized(false);
                            rt.window.focus_window();
                        }
                    }
                }
            }
            #[cfg(target_os = "macos")]
            WieEvent::MenuEvent(menu_event) => {
                // The command goes to the window whose menu the bar shows.
                let id = menu_bar::menu_id_to_guest_id(menu_event.id());
                tracing::debug!(
                    target: "wiegui",
                    menu_id = menu_event.id().0,
                    guest_id = id,
                    "MenuEvent"
                );
                if let Some(handle) = self.handle.as_ref()
                    && let Some((hwnd, _)) = handle.menu_window()
                    // Not behind a modal dialog.
                    && handle.window_enabled(hwnd)
                {
                    handle.post_message(hwnd, input::WM_COMMAND, u64::from(id), 0);
                }
            }
            WieEvent::GuestExited { code: _ } => {
                event_loop.exit();
            }
            // `GuestApps` keeps these.
            WieEvent::Child { .. }
            | WieEvent::Quit
            | WieEvent::ForceQuit
            | WieEvent::KeepWaiting => {}
            WieEvent::DisplaysChanged => {
                let Some(display) = primary_display_metrics() else {
                    return;
                };
                if self.desktop != display {
                    self.desktop = display;
                    if let Some(handle) = &self.handle {
                        handle.set_displays(display);
                    }
                }
            }
            WieEvent::ColorsChanged => {
                if let Some(handle) = &self.handle {
                    handle.post_colors_changed();
                }
            }
            WieEvent::Typed { text, replace } => self.type_text(&text, replace),
            WieEvent::HostInterrupt => {
                // The guest thread already printed the profile report; record
                // WHY the loop ended so `run_gui_windowed` exits 130 — unless
                // the stop was a capture, which is a normal end (exit 0).
                self.host_interrupt_exit = !self.capture_stop && !self.quit_requested;
                event_loop.exit();
            }
            WieEvent::GuestFailed(reason) => {
                self.guest_failure = Some(reason);
                event_loop.exit();
            }
        }
    }
}

/// Run the guest with a winit window.
///
/// `input_script` is a parsed input-script path (see
/// [`crate::gui::input_script`]); `None` runs without scripted input. The
/// script is read and parsed up front so a bad path or syntax fails before
/// the guest thread and event loop start.
///
/// `guest_args` are the argv entries after the module name (the same entries
/// the micro entry threads through). They reach the guest through the session
/// bootstrap options, but only after
/// [`crate::gui::arg_preflight::preflight_guest_args`] verifies that every
/// absolute `C:`/`D:` file argument exists in the mapped volumes — a missing
/// one fails the launch with a clear error before the guest thread starts
/// (the `--gui` contract).
/// Primary monitor size in LOGICAL points — the guest display contract.
///
/// winit 0.30 exposes monitors only from inside the running loop
/// (`ActiveEventLoop`), but the guest thread spawns before `event_loop.run`,
/// so the pre-spawn query goes straight to AppKit: `NSScreen.mainScreen`'s
/// frame is already in points, no scale-factor conversion needed. Requires a
/// live NSApplication on the main thread — winit's EventLoop build
/// initializes AppKit on macOS, and this runs right after it.
#[cfg(target_os = "macos")]
fn primary_display_metrics() -> Option<DisplayMetrics> {
    let marker = objc2::MainThreadMarker::new()?;
    let screens = objc2_app_kit::NSScreen::screens(marker);
    // The one with the menu bar; `mainScreen` is that of the active window.
    let screen = screens.firstObject()?;
    let size = screen.frame().size;
    let width = size.width.round();
    let height = size.height.round();
    // Reject degenerate/NaN frames before converting.
    if !width.is_finite() || width < 1.0 || !height.is_finite() || height < 1.0 {
        return None;
    }
    // Clamp before converting so the f64→i32 step cannot saturate.
    let scale = wie_runtime::host::host_scale();
    let point = |value: f64| (value * scale).round().clamp(0.0, f64::from(i32::MAX)) as i32;
    let mut display = DisplayMetrics::new(point(width), point(height));
    let side = |value: f64| (value * scale).round() as i32;
    // AppKit counts from the bottom left corner, Windows from the top left.
    let rect = |frame: objc2_foundation::NSRect| {
        let top = height - frame.origin.y - frame.size.height;
        (
            side(frame.origin.x),
            side(top),
            side(frame.origin.x + frame.size.width),
            side(top + frame.size.height),
        )
    };
    display.work_area = rect(screen.visibleFrame());
    for (slot, screen) in display.others.iter_mut().zip(screens.iter().skip(1)) {
        *slot = Some(Monitor {
            rect: rect(screen.frame()),
            work: rect(screen.visibleFrame()),
        });
    }
    Some(display)
}

#[cfg(not(target_os = "macos"))]
fn primary_display_metrics() -> Option<DisplayMetrics> {
    None
}

/// Hide the menu bar and Dock for a fullscreen guest window, or show them again.
///
/// The same presentation options winit sets for a borderless game: the guest
/// asked for the whole desktop, so the system chrome would otherwise sit on
/// top of it (the menu bar's 25 points come out of the guest's usable area).
/// Best-effort — no live NSApplication means no system chrome to hide.
#[cfg(target_os = "macos")]
fn hide_menu_bar(hidden: bool) {
    let Some(marker) = objc2::MainThreadMarker::new() else {
        return;
    };
    let app = objc2_app_kit::NSApplication::sharedApplication(marker);
    app.setPresentationOptions(if hidden {
        objc2_app_kit::NSApplicationPresentationOptions::HideDock
            | objc2_app_kit::NSApplicationPresentationOptions::HideMenuBar
    } else {
        objc2_app_kit::NSApplicationPresentationOptions::Default
    });
}

#[cfg(not(target_os = "macos"))]
fn hide_menu_bar(_hidden: bool) {}

/// Give a guest process the native side of the host: the wake-up of the event
/// loop, and the panels and alerts that are macOS's own.
fn connect_host(
    handle: &GuestHandle,
    wake: wie_runtime::host::WakeCallback,
    window_slots: &ParentWindowSlots,
) {
    handle.set_wake(wake);
    // Native print operations: EndDoc hands the completed
    // pages to a real NSPrintOperation (printer / "Save as
    // PDF") instead of writing the WIE_PRINT_TO BMP oracle.
    // The guest thread blocks until the operation finishes;
    // its success flag is the EndDoc return value. The
    // operation shows the system print panel, which is where
    // the user picks the destination and its options.
    #[cfg(target_os = "macos")]
    crate::gui::print::register_native_print_job_bridge(handle);

    // The open/save panels (`GetOpenFileNameA/W`,
    // `GetSaveFileNameA/W`) are real macOS
    // NSOpenPanel/NSSavePanel dialogs rather than Wine's
    // in-guest Explorer windows: the `comdlg32` handlers
    // park the guest on this bridge, which blocks until
    // the panel is dismissed, and the handler's re-entry
    // writes the pick into the guest's `OPENFILENAME`.
    crate::gui::file_dialog::register_native_file_dialog_bridge(handle, Arc::clone(window_slots));

    // Register the native-alert MessageBox bridge. The
    // MessageBoxA/W handlers never call this directly:
    // they return MessageBoxBridgeRequested, the runtime
    // drops the shared state lock, and THIS callback runs
    // on the guest thread, which blocks until the user
    // clicks — MessageBox semantics — while the alert
    // itself runs modal on the main thread. It is our own
    // NSAlert and not `rfd`'s dialog: `rfd`'s message
    // dialog is the only code in the tree that reaches
    // `CFUserNotificationDisplayAlert`, and it reaches it
    // whenever it has no parent, which is what a window
    // being torn down looks like (see the closure).
    #[cfg(target_os = "macos")]
    handle.set_message_box_bridge(Box::new(move |caption, text, mb_type| {
        tracing::info!(
            target: "wiegui",
            "MessageBox: {caption}: {text} (type 0x{mb_type:x})"
        );
        // Always our own NSAlert, never `rfd`, because
        // `rfd::MessageDialog::show` takes the legacy
        // `CFUserNotificationDisplayAlert` path whenever
        // it has no parent — and "no parent" is decided
        // from the raw window handle, which fails to
        // resolve exactly when the owning window is
        // going away. A guest that closes with an
        // unsaved document asks its question at that
        // moment, so the parented call landed on the
        // legacy path anyway and printed
        // "CFUserNotificationDisplayAlert: called from
        // main application thread, will block waiting
        // for a response" on the way out. `runModal`
        // on a bare NSAlert is app-modal like the
        // Win32 call and never touches that API.
        show_ns_alert(caption, text, mb_type)
    }));
    #[cfg(target_os = "macos")]
    handle.set_popup_menu_bridge(native_dialog::show_context_menu);
    #[cfg(target_os = "macos")]
    handle.set_task_dialog_bridge(Box::new(native_dialog::show_task_dialog));
}

pub fn run_gui_windowed(
    path: &std::path::Path,
    input_script: Option<std::path::PathBuf>,
    bottle_root: Option<&std::path::Path>,
    drive_d_root: Option<&std::path::Path>,
    app_dir: Option<&std::path::Path>,
    guest_args: &[String],
    capture: Option<crate::gui::capture::FrameCapture>,
) -> Result<()> {
    // FS policy: an exe outside the bottle runs from a drive_c copy so the
    // guest identity's `C:\Program Files\{name}\{name}.exe` label maps back
    // to a real bottle file (the non-GUI run entries wire `stage_run_source`
    // at the same point, before the session build). Only the exe is staged
    // by default; `--app-dir` names a complete folder instead. The resolved
    // roots reach the session through `SessionOptions` (typed, `Send`), not
    // through `WIE_ROOT` / `WIE_DRIVE_D`: the session is constructed on the
    #[cfg(target_os = "macos")]
    let url_bridge = if input_script.is_none() {
        match crate::gui::url_handler::try_relay_or_bind(bottle_root, path, guest_args) {
            crate::gui::url_handler::BridgeStart::Relayed => return Ok(()),
            crate::gui::url_handler::BridgeStart::Primary(bridge) => Some(bridge),
            crate::gui::url_handler::BridgeStart::Disabled => None,
        }
    } else {
        None
    };
    // spawned guest thread, and mutating the process environment there would
    // be a data race with every other reader of it.
    let prepared = crate::commands::prepare_run(
        path,
        crate::commands::RunSetup {
            bottle_root,
            drive_d_root,
            stage: crate::commands::StageMode::from_run_entry(app_dir),
            guest_args,
        },
    )?;
    let staged = prepared.staged;

    // Read the guest executable's identity out of its own resources: the
    // display name (FileDescription → ProductName → file stem) and the icon
    // (first RT_GROUP_ICON, decoded to RGBA8). Best-effort by construction —
    // a thin or unreadable binary degrades to its stem and no icon.
    let identity = crate::gui::identity::GuiIdentity::load(&staged.run_path);

    // Explicit guest argv entries that name absolute `C:`/`D:` files must
    // exist in the mapped volumes BEFORE the guest thread starts — a missing
    // one is a launch error, not a runtime open failure. The volumes here are
    // the exact roots handed to the session, so the preflight and the guest
    // agree on what `C:\…` / `D:\…` mean. Deliberately does not touch
    // FileDialogPolicy: GetOpenFileName stays interactive.
    let mut session_options =
        crate::gui::arg_preflight::preflight_guest_args(guest_args, &prepared.volumes)?;
    // The staged roots and the staged app folder (Windows launch semantics:
    // the guest resolves relative resource paths from the staged exe's
    // directory) come from the same prepared run.
    session_options.bottle_root = prepared.session_options.bottle_root;
    session_options.drive_d_root = prepared.session_options.drive_d_root;
    session_options.current_directory = staged.guest_current_directory;
    let script_steps = match &input_script {
        Some(script_path) => Some(crate::gui::input_script::read_script(script_path)?),
        None => None,
    };
    #[cfg(target_os = "macos")]
    chrome::set_app_name(&identity.name);
    #[cfg(target_os = "macos")]
    crate::gui::clipboard::connect();
    let event_loop = EventLoop::<WieEvent>::with_user_event()
        .build()
        .context("build event loop")?;
    #[cfg(target_os = "macos")]
    chrome::install(&event_loop.create_proxy());
    // The Dock tile can only be set once AppKit's shared application exists,
    // which winit's event-loop build creates on this (the main) thread.
    identity.apply_dock_icon();
    // Guest display dimensions = the primary monitor's LOGICAL size in
    // points, captured before the guest thread spawns. winit creates windows
    // in logical points on Retina macOS, so a guest frame rendered at this
    // size matches the window's coordinate space 1:1; the presenter's
    // fullscreen-triangle blit GPU-upscales it across the physical surface.
    // `None` falls back to DisplayMetrics::DEFAULT via SessionOptions.
    session_options.display_metrics = primary_display_metrics();
    let desktop = session_options
        .display_metrics
        .unwrap_or(DisplayMetrics::DEFAULT);
    let proxy = event_loop.create_proxy();
    // Per-top-level parent slots for the native dialog bridges: the bridges
    // (registered on the guest thread BEFORE any window exists) read the
    // focused/primary window's slot to parent their rfd dialogs; `WieApp`
    // fills each slot when its window is created. Clone for the guest
    // thread; the original moves into `WieApp`.
    let window_slots: ParentWindowSlots = Arc::new(Mutex::new(HashMap::new()));
    // ... and the guest thread gets its own handle to the same map: the native
    // panel bridges (registered there, before any window exists) read the
    // focused window's slot to parent their panel.
    let window_slots_guest = Arc::clone(&window_slots);

    let child_proxy = proxy.clone();
    wie_runtime::host::on_child_process(Box::new(move |pid, started| {
        let event = match started {
            Some((handle, path)) => {
                let slots = ParentWindowSlots::default();
                let wake_proxy = child_proxy.clone();
                let wake = Arc::new(move || {
                    let published_at = Instant::now();
                    let event = ChildEvent::Frame { published_at };
                    drop(wake_proxy.send_event(WieEvent::Child { pid, event }));
                });
                connect_host(&handle, wake, &slots);
                ChildEvent::Started(Box::new(handle), path, slots)
            }
            None => ChildEvent::Ended,
        };
        drop(child_proxy.send_event(WieEvent::Child { pid, event }));
    }));

    let handle_rx = {
        let (tx, rx) = mpsc::channel::<GuestHandle>();
        let proxy = proxy.clone();
        let control = Arc::new(GuiControl::new());

        wie_runtime::host::enable_web_views();
        thread::Builder::new()
            .name("wie-guest-primary".into())
            .stack_size(GUEST_THREAD_STACK_BYTES)
            .spawn(move || {
                match RuntimeSession::new_with_options(
                    &staged.run_path,
                    MessageQueueIdlePolicy::YieldOnIdle,
                    wie_runtime::DEFAULT_LAYOUT.with_env_overrides(),
                    session_options,
                ) {
                    Ok(mut session) => {
                        // The font, find and page-setup dialogs are the guest's
                        // own `comdlg32.dll`; only the open/save panels (below)
                        // and the MessageBox alert are native.
                        let handle = session.guest_handle();

                        // Wave 2: the D3D9 Draw*/Clear handlers record ops
                        // and Present flushes the stream to the capture
                        // render thread (which replays + publishes off the
                        // big lock) — the only GUI render-thread path.
                        // Default-on for GUI sessions now that
                        // the hash-equivalence + RT read-back gates pass;
                        // `WIE_CAPTURE_STREAM=0` opts back out to the
                        // legacy in-handler raster path. The handle's Drop
                        // stops + joins the thread at teardown.
                        let _capture_streamer = {
                            let capture_proxy = proxy.clone();
                            handle.enable_capture_stream(Box::new(move || {
                                drop(capture_proxy.send_event(WieEvent::Frame {
                                    published_at: Instant::now(),
                                }));
                            }))
                        };

                        let wake_proxy = proxy.clone();
                        let wake = std::sync::Arc::new(move || {
                            drop(wake_proxy.send_event(WieEvent::Frame {
                                published_at: Instant::now(),
                            }));
                        });
                        connect_host(&handle, wake, &window_slots_guest);

                        drop(tx.send(handle));

                        // Run the guest.
                        let run_t0 = std::time::Instant::now();
                        let result = run_windowed(&mut session, &control);
                        // Ctrl+C under `WIE_RUNTIME_PROFILE`: THIS thread owns
                        // the session, so the report can only print here — the
                        // event loop never had access to it (same shape as
                        // gui/headless.rs). CPU-time deltas stay 0; wall time
                        // plus the host counters are the part a manual Ctrl+C
                        // collection cares about.
                        // A `--screenshot-on-frame` capture requests the same
                        // in-pump stop a Ctrl+C does, so it unwinds here and
                        // the report prints before the process can exit — that
                        // is what makes a 40-frame measurement cost seconds
                        // instead of a wall-clock timeout.
                        let interrupted = matches!(&result, Ok(GuiOutcome::HostInterrupt));
                        if interrupted {
                            session.finalize_profile(run_t0.elapsed().as_nanos(), 0, 0);
                            if session.profile_enabled() {
                                eprintln!("{}", session.profile().report());
                            }
                        }
                        let code = control.exit_code.load(std::sync::atomic::Ordering::SeqCst);
                        let failure = match result {
                            Ok(GuiOutcome::Stopped(reason)) => {
                                Some(format!("guest stopped: {reason}"))
                            }
                            Err(e) => Some(format!("guest loop failed: {e:#}")),
                            Ok(_) => None,
                        };
                        if interrupted {
                            drop(proxy.send_event(WieEvent::HostInterrupt));
                        } else if let Some(reason) = failure {
                            tracing::error!("{reason}");
                            drop(proxy.send_event(WieEvent::GuestFailed(reason)));
                        } else {
                            drop(proxy.send_event(WieEvent::GuestExited { code }));
                        }
                    }
                    Err(e) => tracing::error!("session: {e}"),
                }
            })
            .context("spawn guest thread")?;

        rx
    };

    let handle = handle_rx.recv().context("recv handle")?;

    let front: FrontHandle = Arc::new(Mutex::new(handle.clone()));

    // Scripted input driver: posts WM_KEYDOWN/WM_CHAR/WM_COMMAND to the guest
    // on its own schedule once the guest window exists.
    let scripted = script_steps.is_some();
    if let Some(steps) = script_steps {
        crate::gui::input_script::spawn(Arc::clone(&front), proxy.clone(), steps)?;
    }

    // Windows are created lazily when frames arrive (in user_event):
    // reconciliation creates a winit window per guest top-level.
    #[cfg(target_os = "macos")]
    let _url_bridge = match url_bridge {
        Some(bridge) => Some(bridge.attach(handle.clone())),
        None => {
            crate::gui::url_handler::attach_direct(handle.clone());
            None
        }
    };
    let mut root = WieApp::new(handle, window_slots, identity, desktop, scripted);
    root.capture = capture;
    let mut app = GuestApps::new(
        root,
        #[cfg(target_os = "macos")]
        path.parent().map(std::path::Path::to_path_buf),
        front,
        proxy,
    );

    event_loop
        .run_app(&mut app)
        .map_err(|e| anyhow::anyhow!("event loop: {e}"))?;

    // Profiling Ctrl+C stop: report status 130 (128 + SIGINT, the Unix
    // convention for "terminated by Ctrl+C"). A direct exit is acceptable
    // here: the event loop has fully finished and the guest thread already
    // printed the report; the atexit terminal hook (installed with the signal
    // hooks) re-runs the idempotent restore, so no drop-guard teardown is
    // skipped on the GUI path.
    if app.root.host_interrupt_exit {
        std::process::exit(130);
    }
    if let Some(reason) = app.root.guest_failure {
        anyhow::bail!(reason);
    }
    Ok(())
}

#[cfg(all(test, target_os = "macos"))]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use std::time::Duration;

    use super::{
        OCCLUDED_RETRY_MAX, OCCLUDED_RETRY_MS, PARKED_RETRY_MS, WHEEL_DELTA,
        native_dialog::{default_button, message_box_buttons},
        retry_delay, should_rebuild_menu_bar, wheel_steps, window_attributes,
    };

    /// The first sync must install the bar **even with no guest menu**: the host's
    /// Quit item (Cmd+Q) lives there. An empty list equals the initial empty cache,
    /// so a plain "rebuild on change" skipped the install and left Cmd+Q unbound.
    #[test]
    fn the_first_menu_sync_installs_the_bar_even_with_no_guest_menu() {
        let empty: Vec<super::MenuNode> = Vec::new();
        assert!(
            should_rebuild_menu_bar(false, &empty, &empty),
            "first sync must install the bar so Cmd+Q exists"
        );
        assert!(
            !should_rebuild_menu_bar(true, &empty, &empty),
            "an unchanged menu must not rebuild the AppKit menu every frame"
        );
        let one = vec![super::MenuNode {
            popup: false,
            id: 0x101,
            title: "File".to_owned(),
            enabled: true,
            checked: false,
            separator: false,
            accelerator: None,
            children: Vec::new(),
        }];
        assert!(
            should_rebuild_menu_bar(true, &one, &empty),
            "a guest menu appearing later still rebuilds"
        );
    }

    /// A physical wheel notch (LineDelta ±1 → ±120) emits exactly one notch
    /// per event and leaves no residue.
    #[test]
    fn wheel_notches_full_notch_emits_immediately() {
        let mut accum = 0.0_f32;
        assert_eq!(wheel_steps(&mut accum, 120.0, WHEEL_DELTA), 1);
        assert_eq!(accum, 0.0);
        assert_eq!(wheel_steps(&mut accum, -120.0, WHEEL_DELTA), -1);
        assert_eq!(accum, 0.0);
    }

    /// Trackpad flicks (PixelDelta, 10–60 px per event) accumulate across
    /// events until a whole 120-unit notch forms — a 3×40 flick scrolls.
    #[test]
    fn wheel_notches_accumulates_trackpad_flicks() {
        let mut accum = 0.0_f32;
        assert_eq!(wheel_steps(&mut accum, 40.0, WHEEL_DELTA), 0);
        assert_eq!(accum, 40.0);
        assert_eq!(wheel_steps(&mut accum, 40.0, WHEEL_DELTA), 0);
        assert_eq!(accum, 80.0);
        assert_eq!(wheel_steps(&mut accum, 40.0, WHEEL_DELTA), 1);
        assert_eq!(accum, 0.0);
    }

    /// Negative accumulation mirrors the positive case (scrolling down).
    #[test]
    fn wheel_notches_accumulates_downward_flicks() {
        let mut accum = 0.0_f32;
        assert_eq!(wheel_steps(&mut accum, -60.0, WHEEL_DELTA), 0);
        assert_eq!(accum, -60.0);
        assert_eq!(wheel_steps(&mut accum, -60.0, WHEEL_DELTA), -1);
        assert_eq!(accum, 0.0);
    }

    /// A fast flick that exceeds a notch emits the whole-notch part and
    /// carries the remainder into the next event.
    #[test]
    fn wheel_notches_emits_whole_notches_keeps_remainder() {
        let mut accum = 0.0_f32;
        assert_eq!(wheel_steps(&mut accum, 250.0, WHEEL_DELTA), 2);
        assert_eq!(accum, 10.0);
        assert_eq!(wheel_steps(&mut accum, 110.0, WHEEL_DELTA), 1);
        assert_eq!(accum, 0.0);
    }

    /// Every `MB_*` button set shows its own buttons, icon bits aside, and the
    /// default is the one the guest named.
    #[test]
    fn message_boxes_offer_the_buttons_the_guest_asked_for() {
        let ids = |mb_type| -> Vec<i32> {
            let buttons = message_box_buttons(mb_type).iter();
            buttons.map(|(id, _)| *id).collect()
        };
        assert_eq!(ids(0x00), [1]);
        assert_eq!(ids(0x01), [1, 2]);
        assert_eq!(ids(0x02), [3, 4, 5], "Abort, Retry, Ignore");
        assert_eq!(ids(0x03 | 0x30), [6, 7, 2]);
        assert_eq!(ids(0x04), [6, 7]);
        assert_eq!(ids(0x05), [4, 2], "Retry, Cancel");
        assert_eq!(ids(0x06), [2, 10, 11], "Cancel, Try Again, Continue");
        assert_eq!(ids(0x0F), [1], "no such set");
        assert_eq!(default_button(0x03, 3), 0);
        assert_eq!(default_button(0x103, 3), 1);
        assert_eq!(default_button(0x203, 3), 2);
        assert_eq!(default_button(0x300, 1), 0, "no fourth button");
    }

    // -----------------------------------------------------------------------
    // F1 scale plumbing (fidelity lane 1): the guest space is LOGICAL 96-DPI
    // pixels; winit reports PHYSICAL. These pin the window-boundary
    // conversions the input/resize/geometry paths share.
    // -----------------------------------------------------------------------

    /// The guest's first window is created at its LOGICAL 96-DPI size —
    /// winit multiplies by the device scale factor itself.
    #[test]
    fn window_attributes_use_logical_size() {
        use wie_runtime::host::FrameStyle;
        let decorated = FrameStyle {
            decorated: true,
            resizable: true,
            own_caption: false,
        };
        let attrs = window_attributes("notepad", 640, 480, decorated);
        assert_eq!(
            attrs.inner_size,
            Some(winit::dpi::Size::Logical(winit::dpi::LogicalSize::new(
                640.0, 480.0
            )))
        );
        let attrs = window_attributes("t", 100, 100, decorated);
        assert_eq!(
            attrs.inner_size,
            Some(winit::dpi::Size::Logical(winit::dpi::LogicalSize::new(
                100.0, 100.0
            )))
        );
    }

    /// The host window's chrome comes from the guest's style, not from a
    /// default: a `WS_POPUP` fullscreen guest gets no host decorations and no
    /// user resizing, a normal `WS_OVERLAPPEDWINDOW` guest gets both.
    #[test]
    fn window_attributes_follow_the_guest_frame() {
        use wie_runtime::host::FrameStyle;
        // SDL's borderless fullscreen window: WS_CLIPSIBLINGS|WS_CLIPCHILDREN|
        // WS_POPUP|WS_VISIBLE — no caption, no thick frame.
        let popup = FrameStyle::from_guest_style(0x9600_0000);
        assert!(!popup.decorated, "a WS_POPUP window has no caption");
        assert!(!popup.resizable, "a WS_POPUP window has no resize border");
        let attrs = window_attributes("DOOM Retro", 1726, 1146, popup);
        assert!(!attrs.decorations, "no macOS titlebar over it");
        assert!(!attrs.resizable, "no host resize border either");

        // A notepad-shaped window: WS_OVERLAPPEDWINDOW (0x00CF_0000) plus
        // WS_VISIBLE — captioned and resizable.
        let overlapped = FrameStyle::from_guest_style(0x10CF_0000);
        assert!(overlapped.decorated);
        assert!(overlapped.resizable);
        let attrs = window_attributes("RNotepad", 640, 480, overlapped);
        assert!(attrs.decorations);
        assert!(attrs.resizable);

        // WS_CAPTION without WS_THICKFRAME is a fixed-size dialog: chrome, but
        // no resize border — exactly what Windows shows.
        let dialog = FrameStyle::from_guest_style(0x10C8_0000);
        assert!(dialog.decorated);
        assert!(!dialog.resizable);
    }

    /// The WM_SIZE settle posts the guest LOGICAL size: physical inner_size
    /// ÷ sf with the crate's rounding.
    #[test]
    fn settle_posts_logical_size() {
        use crate::gui::input::physical_size_to_dimension;
        use wie_runtime::host::Dimension;
        // Retina 2×: a 1280×960 physical window is a 640×480 logical window.
        assert_eq!(
            physical_size_to_dimension(1280, 960, 2.0),
            Dimension::new(640, 480)
        );
        // Non-integer division rounds half away from zero (320.5 → 321).
        assert_eq!(
            physical_size_to_dimension(641, 481, 2.0),
            Dimension::new(321, 241)
        );
        // Scale factor 1.0 reproduces today's physical-as-logical posting.
        assert_eq!(
            physical_size_to_dimension(640, 480, 1.0),
            Dimension::new(640, 480)
        );
        assert_eq!(
            physical_size_to_dimension(886, 776, 1.0),
            Dimension::new(886, 776)
        );
    }

    /// The retry policy for a `NotDrawn` present: the first skip of a frame
    /// retries immediately; repeat skips re-arm throttled — fast while
    /// visible, slow while occluded, and at most `OCCLUDED_RETRY_MAX` slow
    /// tries before the frame parks. A new frame (`retried_once` reset by a
    /// publish wake) always gets a fresh immediate attempt, even while
    /// parked. This is what bounds the occluded-window spin — the pre-bound
    /// app re-requested unconditionally, so a window that stayed occluded
    /// (acquire keeps timing out) looped forever.
    #[test]
    fn present_retry_delay_policy() {
        // First skip of a frame: immediate.
        assert_eq!(retry_delay(false, false, 0), Some(Duration::ZERO));
        assert_eq!(retry_delay(false, true, 0), Some(Duration::ZERO));
        // Repeat skip, visible: fast cadence.
        assert_eq!(
            retry_delay(true, false, 0),
            Some(Duration::from_millis(PARKED_RETRY_MS))
        );
        // Repeat skip, occluded: slow cadence, capped at the bound.
        assert_eq!(
            retry_delay(true, true, 0),
            Some(Duration::from_millis(OCCLUDED_RETRY_MS))
        );
        assert_eq!(
            retry_delay(true, true, OCCLUDED_RETRY_MAX - 1),
            Some(Duration::from_millis(OCCLUDED_RETRY_MS))
        );
        assert_eq!(
            retry_delay(true, true, OCCLUDED_RETRY_MAX),
            None,
            "parked once the occluded bound is spent"
        );
        // A new frame always gets a fresh immediate attempt, even while
        // parked (the publish wake reset `retried_once`).
        assert_eq!(
            retry_delay(false, true, OCCLUDED_RETRY_MAX),
            Some(Duration::ZERO)
        );
    }
}
