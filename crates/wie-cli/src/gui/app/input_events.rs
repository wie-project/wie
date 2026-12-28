//! winit `WindowEvent` → guest-message translation: the body of
//! `ApplicationHandler::window_event`, moved out of `app.rs` (file-size cap).
//!
//! Raw key/mouse mapping lives in [`crate::gui::input`]; this module owns the
//! guest-message construction (the WM_* posts) and the per-window present
//! (`RedrawRequested`) and resize (`Resized`) accounting that share the
//! dispatch. The trait impl in `super` delegates here, so the event path is
//! behavior-identical to a single in-place handler.
//!
//! # Raw input (`WM_INPUT`)
//!
//! Each keyboard/mouse arm additionally feeds the RawInput lane through
//! [`wie_runtime::GuestHandle::post_raw_keyboard`] /
//! [`wie_runtime::GuestHandle::post_raw_mouse_move`] /
//! [`wie_runtime::GuestHandle::post_raw_mouse_button`] /
//! [`wie_runtime::GuestHandle::post_raw_mouse_wheel`]. Those methods own the
//! whole lane: the `RAWINPUT` encoding, the registration/exclusion filtering,
//! and the `WM_INPUT` posts. This module only names the target windows, because
//! that is the one part the host knows. **The records are SYNTHESIZED from the
//! keyboard and mouse state WIE already tracks** — macOS exposes no raw HID
//! stream and winit has no portable raw-input event, so WIE never sees a
//! hardware report (the deviation list lives in `user32::raw_input`'s module
//! docs).
//!
//! Like every other message here, the `WM_INPUT`s go out through
//! [`wie_runtime::GuestHandle::post_message`], which routes them to the queue of
//! the thread that owns the window. Nothing on this path takes the big
//! `WinApiState` lock: the window reads go through the presenter mirror
//! ([`WieApp::mouse_target`] and friends) and the RawInput state has its own
//! module-local mutex, because a guest thread holds the big lock for the whole
//! of an API call.

use std::sync::Arc;
use std::time::{Duration, Instant};

use winit::event::WindowEvent;
use winit::platform::modifier_supplement::KeyEventExtModifierSupplement;
use winit::window::WindowId;

use wie_runtime::host::{ClientPoint, HOST_GEOMETRY_WPARAM, HostMouseButton};

use super::chrome::pointer_in;
use super::text_input;
use super::{WHEEL_DELTA, WieApp, client_origin, post_host_move, wheel_steps};
use crate::gui::input;

// Whether a present actually drew its frame — the RedrawRequested arm records
// the frame as presented ONLY when it reached the screen (a skipped present
// must stay retryable).
use crate::gui::present::PresentOutcome;

/// The message for a left-button press: WM_LBUTTONDBLCLK when it lands on the
/// SAME target window within the double-click time window AND the double-click
/// slop rectangle of the previous press (`last`), WM_LBUTTONDOWN otherwise.
/// Every press refreshes `last`, so the host re-creates the message Windows
/// itself synthesizes from `GetDoubleClickTime` / `SM_CXDOUBLECLK` (Windows
/// tracks double-clicks per window). `slop` is the [`input::DOUBLE_CLICK_SLOP_PX`]
/// distance scaled to the window's PHYSICAL pixels — winit reports cursor
/// positions physically, and both presses are compared in that space. A free
/// function (not a method) so the MouseInput arm can call it while
/// `self.handle` is borrowed.
fn left_press_message(
    last: &mut Option<(Instant, f64, f64, u64)>,
    cursor: (f64, f64),
    hwnd: u64,
    slop: f64,
) -> u32 {
    let now = Instant::now();
    let (x, y) = cursor;
    let dbl = last.is_some_and(|(t, lx, ly, last_hwnd)| {
        last_hwnd == hwnd
            && now.saturating_duration_since(t)
                <= Duration::from_millis(input::DOUBLE_CLICK_TIME_MS)
            && (x - lx).abs() <= slop
            && (y - ly).abs() <= slop
    });
    *last = Some((now, x, y, hwnd));
    if dbl {
        input::WM_LBUTTONDBLCLK
    } else {
        input::WM_LBUTTONDOWN
    }
}

impl WieApp {
    /// The winit `WindowEvent` handler body — guest-message translation plus
    /// the present/resize dispatch, on the event-loop thread.
    pub(super) fn dispatch_window_event(&mut self, window_id: WindowId, event: WindowEvent) {
        // Handle events that need early processing before the runtime guard.
        match &event {
            WindowEvent::CloseRequested => {
                // WM_CLOSE to the event window's own guest HWND, so closing
                // any top-level (the main window OR a dialog) asks the guest
                // to destroy exactly that window.
                if let Some(handle) = self.handle.as_ref()
                    && let Some(rt) = self.windows.get(&window_id)
                    && handle.window_enabled(rt.hwnd.as_u64())
                {
                    handle.post_message(rt.hwnd.as_u64(), input::WM_CLOSE, 0, 0);
                }
                return;
            }
            WindowEvent::KeyboardInput { event, .. } => {
                // The guest's SetFocus state is authoritative: keys go to the
                // focus window (whatever top-level it lives in), falling back
                // to the event window's own hwnd when nothing has focus.
                let Some(handle) = self.handle.as_ref() else {
                    return;
                };
                let Some(event_hwnd) = self.windows.get(&window_id).map(|rt| rt.hwnd.as_u64())
                else {
                    return;
                };
                let hwnd = handle.focus_window().unwrap_or(event_hwnd);
                let pressed = matches!(event.state, winit::event::ElementState::Pressed);
                if pressed && text_input::was_taken(event, self.modifiers) {
                    return;
                }
                let (vk, side) = input::virt_key_and_side_from_physical(event.physical_key);
                // Feed the guest keyboard-state table so GetKeyState /
                // GetAsyncKeyState / IsDialogMessage (Shift+Tab) see
                // real key state, not stale zeros.
                handle.set_key_state(vk, pressed);
                self.held_keys.retain(|held| *held != vk);
                if pressed {
                    self.held_keys.push(vk);
                }
                if !handle.window_enabled(hwnd) {
                    return;
                }
                let is_alt_key = matches!(
                    event.physical_key,
                    winit::keyboard::PhysicalKey::Code(
                        winit::keyboard::KeyCode::AltLeft | winit::keyboard::KeyCode::AltRight
                    )
                );
                let ctrl = self.modifiers.control_key() || self.modifiers.super_key();
                let plain = event.key_without_modifiers();
                let is_altgr = event
                    .text
                    .as_deref()
                    .is_some_and(|text| input::option_is_altgr(text, plain.to_text()));
                let is_alt = is_alt_key || (self.modifiers.alt_key() && !ctrl && !is_altgr);
                // Windows sends WM_SYSKEY* INSTEAD of WM_KEY*, not in addition:
                // the system-key variant is chosen by whether `Alt` is held, so
                // an Alt+key press is one message, not two.
                let key_message = match (pressed, is_alt) {
                    (true, true) => input::WM_SYSKEYDOWN,
                    (true, false) => input::WM_KEYDOWN,
                    (false, true) => input::WM_SYSKEYUP,
                    (false, false) => input::WM_KEYUP,
                };
                let mut lparam = input::key_lparam(vk, side, pressed);
                if event.repeat {
                    lparam |= input::PREVIOUS_DOWN;
                }
                if is_alt && pressed {
                    lparam |= input::ALT_HELD;
                }
                // Raw input first: `RIDEV_EXCLUDE` (winuser.h:6468) asks for
                // the legacy WM_KEY* messages of the keyboard class to be
                // suppressed in favour of WM_INPUT, and the WM_CHARs translated
                // from them go with them — so a registered-and-excluding guest
                // sees WM_INPUT only. The lane does the registration filtering,
                // so this is a no-op for a guest that never registered.
                handle.post_raw_keyboard(hwnd, Some(event_hwnd), vk, pressed, key_message);
                if handle.legacy_keyboard_input_excluded(hwnd) {
                    return;
                }
                handle.post_message(hwnd, key_message, u64::from(vk), lparam);
                if !pressed {
                    return;
                }
                let (char_message, text) = if is_alt {
                    (input::WM_SYSCHAR, plain.to_text())
                } else {
                    (input::WM_CHAR, event.text.as_deref())
                };
                for typed in text.unwrap_or_default().chars() {
                    let character = if ctrl && !is_altgr {
                        input::control_char(typed)
                    } else {
                        Some(typed)
                    };
                    // A message carries one UTF-16 unit.
                    for unit in character.iter().collect::<String>().encode_utf16() {
                        handle.post_message(hwnd, char_message, u64::from(unit), lparam);
                    }
                }
                return;
            }
            WindowEvent::Ime(event) => {
                self.input_method(window_id, event);
                return;
            }
            WindowEvent::Occluded(occluded) => {
                let occluded = *occluded;
                if let Some(rt) = self.windows.get_mut(&window_id) {
                    rt.occluded = occluded;
                    if occluded {
                        // Fully covered: every surface acquire fails. The
                        // parked-frame re-arm is throttled to a few slow
                        // tries (`OCCLUDED_RETRY_MS`) rather than cleared —
                        // a frame published while the window was briefly
                        // covered (menu interaction) still gets its chance,
                        // and the bounded cadence cannot spin.
                    } else {
                        // Visible again: a frame may be parked in the
                        // presenter by the bounded-retry present — re-request
                        // the redraw so the parked frame draws, with a fresh
                        // slow-retry budget. winit emits this on macOS when
                        // the occlusion state clears, which is also how the
                        // un-occlusion acceptance test draws its parked frame.
                        rt.occluded_retries = 0;
                        rt.window.request_redraw();
                    }
                }
                return;
            }
            _ => {}
        }

        let Some(ref handle) = self.handle else {
            return;
        };
        // Event-window context: the guest HWND and device scale factor of the
        // winit window the event arrived on (per-entry — a second top-level
        // can sit on a display with a different factor). `None` for a stale
        // event from a window reconciliation already destroyed; those arms
        // fall back to the primary window.
        let event_hwnd = self.windows.get(&window_id).map(|rt| rt.hwnd.as_u64());
        let event_sf = self
            .windows
            .get(&window_id)
            .map_or(1.0, |rt| rt.scale_factor);
        // The primary window's guest HWND — the no-hit fallback for mouse
        // routing.
        let primary_hwnd = self.primary_hwnd.map_or(0, |h| h.as_u64());

        // A dialog box disables the window it is modal to. A release still goes
        // through: the button may have gone down before.
        if matches!(
            event,
            WindowEvent::CursorMoved { .. }
                | WindowEvent::MouseWheel { .. }
                | WindowEvent::DroppedFile(_)
                | WindowEvent::MouseInput {
                    state: winit::event::ElementState::Pressed,
                    ..
                }
        ) && event_hwnd.is_some_and(|hwnd| {
            !handle.window_enabled(hwnd) && handle.capture_target(hwnd, 0, 0).is_none()
        }) {
            return;
        }

        match event {
            WindowEvent::DroppedFile(path) => {
                // The files of one drag arrive one by one and make one message
                // (`flush_drop`). The system reports no pointer moves during a
                // drag, so the point is asked for.
                let at = self
                    .windows
                    .get(&window_id)
                    .and_then(|rt| pointer_in(&rt.window))
                    .unwrap_or_else(|| self.cursor_pos_i32());
                let hwnd = event_hwnd.unwrap_or(primary_hwnd);
                self.drop
                    .get_or_insert_with(|| (hwnd, at, Vec::new()))
                    .2
                    .push(path);
            }
            WindowEvent::RedrawRequested => {
                let Some(rt) = self.windows.get_mut(&window_id) else {
                    return;
                };
                let frame = handle.take_frame(rt.hwnd.as_u64());
                // Frame-indexed capture (`--screenshot-on-frame`): this is
                // the frame the presenter is about to draw, taken from the
                // same per-window slot the present below consumes — the only
                // point where "the Nth published frame" is a frame rather than
                // a wake.
                if let Some(frame) = frame.as_ref() {
                    // The hash/identity test needs bytes, so a guest GPU frame
                    // is read back here (once per render, cached on the
                    // target); a CPU frame hands its Arc over.
                    let captured = self.capture.as_mut().is_some_and(|capture| {
                        let pixels = frame.cpu_pixels();
                        capture.observe_frame(frame.width, frame.height, frame.stride, &pixels)
                    });
                    if captured {
                        // Stop the guest the way Ctrl+C does, so the run
                        // unwinds *inside* the pump (a between-quanta flag is
                        // never observed: DOOM Retro does not return to its
                        // loop, measured) and the thread that owns the session
                        // prints the profile report before the process exits.
                        handle.request_profile_stop();
                        self.capture_stop = true;
                        // Deliberately do NOT `event_loop.exit()` here: the
                        // guest thread prints the report only after it unwinds,
                        // and ending the loop first took the process down
                        // before that happened (measured: screenshot written,
                        // log empty). The guest sends `WieEvent::HostInterrupt`
                        // *after* printing, and that event closes the loop, so
                        // the report is out before `run_app` returns. Verified
                        // externally, by the two events a bystander can see:
                        // frame 10, BMP written at t+131.31 s, process exit at
                        // t+131.41 s — 0.11 s, not the ~20 s an earlier reading
                        // of `wall_ms` implied. The ~130 s is guest work to
                        // frame 10 (14.9 G instructions at 119 M/s), not this
                        // branch. If the request never lands, the caller's
                        // `timeout` still bounds the run.
                        return;
                    }
                }
                if let Some(presenter) = rt.surface.as_mut() {
                    presenter.present_children(&handle.child_frames(rt.hwnd.as_u64()));
                }
                if let Some(frame) = frame {
                    let (dst_w, dst_h) = {
                        let size = rt.window.inner_size();
                        (size.width.max(1), size.height.max(1))
                    };
                    // Skip redundant presents, per window. A frame whose
                    // publish generation matches the last presented one (this
                    // window did NOT republish — some other window woke us) at
                    // an unchanged size is byte-identical: skip the upload.
                    let is_unchanged = rt.last_presented == Some((frame.generation, dst_w, dst_h));
                    if is_unchanged {
                        tracing::debug!(
                            target: "wiegui",
                            hwnd = rt.hwnd.as_u64(),
                            "skipping unchanged frame (generation+size)"
                        );
                        return;
                    }
                    tracing::debug!(
                        "redraw: frame={}x{} dst={}x{}",
                        frame.width,
                        frame.height,
                        dst_w,
                        dst_h,
                    );
                    let present_t0 = if handle.frame_timing_enabled() {
                        Some(Instant::now())
                    } else {
                        None
                    };
                    // The backend scales the frame to the window itself, via
                    // `kCAFilterNearest` — identical nearest semantics to
                    // stretch_nearest. The frame is moved so the backend can
                    // drop the pixel Arc right after the copy; snapshot the
                    // generation (for the skip) and the pixels Arc (to recycle
                    // the buffer) BEFORE the move.
                    let frame_generation = frame.generation;
                    let presented_pixels = Arc::clone(&frame.pixels);
                    let outcome = if let Some(presenter) = rt.surface.as_mut() {
                        match presenter.present(frame, dst_w, dst_h) {
                            Ok(outcome) => outcome,
                            Err(e) => {
                                tracing::error!(target: "wiegui", error = %e, "present failed");
                                PresentOutcome::NotDrawn { retry: false }
                            }
                        }
                    } else {
                        // No present backend (init failed): nothing was drawn.
                        // Leave the frame un-presented so a later retry can
                        // still draw it.
                        PresentOutcome::NotDrawn { retry: false }
                    };
                    if let Some(t0) = present_t0 {
                        handle.record_present_time(t0.elapsed().as_nanos());
                        tracing::debug!(
                            target: "wiegui",
                            present_us = u64::try_from(t0.elapsed().as_micros())
                                .unwrap_or(u64::MAX),
                            "host present"
                        );
                    }
                    match outcome {
                        PresentOutcome::Drawn => {
                            // The presenter dropped its reference during the
                            // upload, so this is the last one: hand the buffer
                            // straight back to the spare pool instead of
                            // pinning it in a keep-alive until the next present.
                            if let Ok(vec) = Arc::try_unwrap(presented_pixels) {
                                handle.store_spare_buffer(rt.hwnd.as_u64(), vec);
                            }
                            rt.last_presented = Some((frame_generation, dst_w, dst_h));
                            tracing::debug!(
                                target: "wiegui",
                                hwnd = rt.hwnd.as_u64(),
                                generation = frame_generation,
                                "frame on screen"
                            );
                            // The frame reached the screen — the next present
                            // starts with a fresh retry budget.
                            rt.note_present_drawn();
                        }
                        PresentOutcome::NotDrawn { retry } => {
                            // The frame never reached the screen (occluded,
                            // out-of-date surface, or a transient acquire
                            // failure). Keep last_presented_* stale — the
                            // ptr_eq skip above would otherwise reject the
                            // retry of this same frame. One scheduling
                            // decision covers every case (see
                            // `WindowRuntime::schedule_present_retry`): the
                            // first skip retries immediately, repeat skips
                            // re-arm at a throttled cadence, and the frame
                            // parks once the bound is spent — so a single
                            // lost present (a modal dialog's first composite
                            // frame, the status-bar toggle) still reaches
                            // the screen, while a persistent skip (an
                            // occluded window) cannot spin the event loop.
                            if retry {
                                rt.schedule_present_retry();
                            }
                        }
                    }
                }
            }
            WindowEvent::ModifiersChanged(mods) => {
                self.modifiers = mods.state();
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor_pos = (position.x.max(0.0), position.y.max(0.0));
                // AppKit drags with the event being handled, so the drag the
                // guest asked for starts here, on a real pointer event.
                if self.window_move.take() == Some(window_id)
                    && let Some(rt) = self.windows.get(&window_id)
                    && rt.window.drag_window().is_ok()
                {
                    // AppKit keeps the release that ends the drag.
                    self.mouse_buttons &= !input::MK_LBUTTON;
                    handle.set_mouse_buttons(self.mouse_buttons);
                    return;
                }
                let mk = self.mouse_key_flags();
                // Route to the topmost child of the EVENT window under the
                // cursor (window_at_in roots at the event window's hwnd).
                let (target, rx, ry) =
                    self.mouse_target(handle, event_hwnd.unwrap_or(primary_hwnd), event_sf);
                let lparam = input::make_lparam(rx as u16, ry as u16);
                // Synthesized RAWMOUSE for the same event: a RELATIVE report
                // carrying the movement since the previous report, which is the
                // one encoding WIE can state exactly. `last_raw_cursor` is the
                // last position this lane reported, so the first move after a
                // window opens reports no movement (there was none to report).
                let (dx, dy) = match self.last_raw_cursor {
                    Some((px, py)) => (rx.saturating_sub(px), ry.saturating_sub(py)),
                    None => (0, 0),
                };
                self.last_raw_cursor = Some((rx, ry));
                // Windows re-asks for the cursor when the pointer moves onto a
                // different window; a move inside one window does not.
                if self.cursor_target != Some(target) {
                    self.cursor_target = Some(target);
                    self.post_set_cursor(handle, target, input::WM_MOUSEMOVE);
                }
                handle.post_raw_mouse_move(target, event_hwnd, dx, dy, u32::from(mk));
                // `RIDEV_EXCLUDE` for the mouse class replaces WM_MOUSEMOVE
                // with the WM_INPUT above. Only that message is suppressed —
                // the GetCursorPos mirror below is a host read, not a guest
                // message, and must keep running.
                if !handle.legacy_mouse_input_excluded(target) {
                    // MSG.pt must share lParam's CHILD-relative space: a guest
                    // reading MSG.pt (e.g. the wndproc's own hit-testing) would
                    // otherwise mix child-relative lParam with top-level-relative
                    // pt in one message and mis-map clicks on child windows (the
                    // EDIT caret landing on a huge char index). WM_DROPFILES is
                    // the exception: it targets the top-level window, where
                    // top-level-relative pt is the same space.
                    handle.post_message_at(
                        target,
                        input::WM_MOUSEMOVE,
                        u64::from(mk),
                        lparam,
                        rx,
                        ry,
                    );
                }
                // Mirror the cursor into guest-screen space for GetCursorPos
                // (level-triggered read, no big lock): the event top-level's
                // record origin plus the client-relative logical position. An
                // unresolvable event window keeps the legacy (0,0) origin.
                let (origin_x, origin_y) = handle
                    .top_level_origin(event_hwnd.unwrap_or(primary_hwnd))
                    .unwrap_or((0, 0));
                handle.set_cursor_pos(
                    origin_x
                        .saturating_add(
                            input::physical_to_logical(position.x.max(0.0), event_sf) as i32
                        ),
                    origin_y
                        .saturating_add(
                            input::physical_to_logical(position.y.max(0.0), event_sf) as i32
                        ),
                );
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let pressed = matches!(state, winit::event::ElementState::Pressed);
                // Track pressed buttons for MK_* flags in subsequent messages.
                let (bit, host_button) = match button {
                    winit::event::MouseButton::Left => (input::MK_LBUTTON, HostMouseButton::Left),
                    winit::event::MouseButton::Right => (input::MK_RBUTTON, HostMouseButton::Right),
                    winit::event::MouseButton::Middle => {
                        (input::MK_MBUTTON, HostMouseButton::Middle)
                    }
                    _ => return,
                };
                self.window_move = None;
                if pressed {
                    self.mouse_buttons |= bit;
                } else {
                    self.mouse_buttons &= !bit;
                }
                // Publish the held-button set for the DirectInput mouse
                // report (`DIMOUSESTATE::rgbButtons`). The whole mask is
                // replaced, so `self.mouse_buttons` is the complete set of
                // buttons down right now; mirror-only, so this never takes the
                // big guest lock. Done before the message posts so a guest
                // that only polls DirectInput (no `WM_MOUSE*` at all) still
                // sees the press.
                handle.set_mouse_buttons(self.mouse_buttons);
                // The target is resolved first so the double-click detection
                // can require both presses on the same window (Windows tracks
                // double-clicks per window). The slop is the EVENT window's
                // physical space (left_press_message borrows `last` mutably,
                // and event_sf is read before the call).
                let (target, rx, ry) =
                    self.mouse_target(handle, event_hwnd.unwrap_or(primary_hwnd), event_sf);
                let msg = match button {
                    winit::event::MouseButton::Left => {
                        if pressed {
                            let slop = input::double_click_slop(event_sf);
                            left_press_message(
                                &mut self.last_left_press,
                                self.cursor_pos,
                                target,
                                slop,
                            )
                        } else {
                            input::WM_LBUTTONUP
                        }
                    }
                    winit::event::MouseButton::Right => {
                        if pressed {
                            input::WM_RBUTTONDOWN
                        } else {
                            input::WM_RBUTTONUP
                        }
                    }
                    winit::event::MouseButton::Middle => {
                        if pressed {
                            input::WM_MBUTTONDOWN
                        } else {
                            input::WM_MBUTTONUP
                        }
                    }
                    _ => return,
                };
                let mk = self.mouse_key_flags();
                // Synthesized RAWMOUSE for the same press/release, at the
                // client-relative position the legacy lParam carries.
                handle.post_raw_mouse_button(
                    target,
                    event_hwnd,
                    host_button,
                    pressed,
                    ClientPoint::new(rx, ry),
                    u32::from(mk),
                );
                if handle.legacy_mouse_input_excluded(target) {
                    return;
                }
                let lparam = input::make_lparam(rx as u16, ry as u16);
                // Windows asks for the cursor before every button message (the
                // click may start a mode in which the app hides it).
                self.post_set_cursor(handle, target, msg);
                // MSG.pt in lParam's child-relative space (see CursorMoved).
                handle.post_message_at(target, msg, u64::from(mk), lparam, rx, ry);
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let point = event_sf * wie_runtime::host::host_scale();
                // Keep the deltas in float units so no part of a slow trackpad
                // gesture is lost (see `wheel_steps`).
                let (delta_x, delta_y) = match delta {
                    winit::event::MouseScrollDelta::LineDelta(x, y) => {
                        (x * WHEEL_DELTA, y * WHEEL_DELTA)
                    }
                    // winit reports trackpad deltas in PHYSICAL pixels
                    // (the macOS backend multiplies the logical points by
                    // the scale factor); the guest surface is LOGICAL
                    // 96-DPI and the notch math is in logical units, so
                    // convert back — without this a Retina (2×) gesture
                    // accumulates twice as many notches. The delta helper
                    // keeps fractional precision for slow scrolling,
                    // unlike the rounded coordinate conversion. Windows apps
                    // scroll about 100 pixels per 120-unit notch, more at a
                    // higher DPI, so the content keeps up with the fingers at
                    // 1.2 per point.
                    winit::event::MouseScrollDelta::PixelDelta(pos) => (
                        input::physical_delta_to_logical(pos.x, point) as f32 * 1.2,
                        input::physical_delta_to_logical(pos.y, point) as f32 * 1.2,
                    ),
                };
                // winit's positive x reveals content on the left, a positive
                // `WM_MOUSEHWHEEL` on the right.
                let delta_x = -delta_x;
                let notch_x = wheel_steps(&mut self.wheel_accum_x, delta_x, WHEEL_DELTA);
                let notch_y = wheel_steps(&mut self.wheel_accum_y, delta_y, WHEEL_DELTA);
                let fine_x = wheel_steps(&mut self.wheel_fine_x, delta_x, 1.0);
                let fine_y = wheel_steps(&mut self.wheel_fine_y, delta_y, 1.0);
                // Feed the DirectInput mouse report's relative `lZ` (mirror
                // only, no big guest lock). Whole notches, not the raw host
                // delta, so a trackpad flick that has not yet reached a notch
                // reports nothing here instead of a fraction of a notch no
                // Windows mouse produces. A zero notch pushes nothing.
                handle.push_wheel_notches(false, notch_y);
                handle.push_wheel_notches(true, notch_x);
                let mk = self.mouse_key_flags();
                // To the window under the pointer, as on macOS and by default
                // on Windows 10; DefWindowProc bubbles it up the parent chain.
                let (target, rx, ry) =
                    self.mouse_target(handle, event_hwnd.unwrap_or(primary_hwnd), event_sf);
                // Synthesized RAWMOUSE per non-zero notch. `RIDEV_EXCLUDE` for
                // the mouse class replaces the legacy WM_MOUSEWHEEL messages
                // with these, so the two are gated by the same flag.
                let excluded = handle.legacy_mouse_input_excluded(target);
                // Unlike every other mouse message, the wheel carries SCREEN
                // coordinates.
                // Chromium drops a wheel whose point is over no window.
                let (origin_x, origin_y) = handle
                    .top_level_origin(event_hwnd.unwrap_or(primary_hwnd))
                    .unwrap_or((0, 0));
                let (cx, cy) = self.cursor_pos;
                let screen_x =
                    origin_x.saturating_add(input::physical_to_logical(cx, event_sf) as i32);
                let screen_y =
                    origin_y.saturating_add(input::physical_to_logical(cy, event_sf) as i32);
                for (horizontal, notches, delta) in
                    [(false, notch_y, fine_y), (true, notch_x, fine_x)]
                {
                    if notches != 0 {
                        handle.post_raw_mouse_wheel(
                            target,
                            event_hwnd,
                            horizontal,
                            notches,
                            ClientPoint::new(rx, ry),
                            u32::from(mk),
                        );
                    }
                    if excluded || delta == 0 {
                        continue;
                    }
                    // The u16 wrap carries the sign, which the guest reads
                    // back as i16.
                    let wparam = input::make_wparam(mk, delta as u16);
                    handle.post_message_at(
                        target,
                        if horizontal {
                            input::WM_MOUSEHWHEEL
                        } else {
                            input::WM_MOUSEWHEEL
                        },
                        wparam,
                        input::make_lparam(screen_x as u16, screen_y as u16),
                        screen_x,
                        screen_y,
                    );
                }
            }
            WindowEvent::Moved(_) => {
                let Some(rt) = self.windows.get_mut(&window_id) else {
                    return;
                };
                let Some(origin) = client_origin(&rt.window) else {
                    return;
                };
                if rt.origin.replace(origin) != Some(origin) {
                    post_host_move(handle, rt.hwnd.as_u64(), origin);
                }
            }
            WindowEvent::CursorEntered { .. } => {
                // Windows sends WM_MOUSEHOVER only for windows that requested
                // tracking via TrackMouseEvent — tracked per window, so check
                // the EVENT window.
                let Some(hwnd) = event_hwnd else {
                    return;
                };
                if handle.mouse_tracking(hwnd) {
                    handle.post_message(hwnd, input::WM_MOUSEHOVER, 0, 0);
                }
            }
            WindowEvent::CursorLeft { .. } => {
                // Windows sends WM_MOUSELEAVE only for tracked windows.
                let Some(hwnd) = event_hwnd else {
                    return;
                };
                if handle.mouse_tracking(hwnd) {
                    handle.post_message(hwnd, input::WM_MOUSELEAVE, 0, 0);
                }
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                // The window moved to a display (or setting) with a different
                // device scale factor. The guest sees the same LOGICAL size,
                // so refresh the factor the input and resize paths divide by,
                // then request a fresh render at the new scale — the next
                // frame covers it.
                if let Some(rt) = self.windows.get_mut(&window_id) {
                    rt.scale_factor = scale_factor / wie_runtime::host::host_scale();
                    rt.window.request_redraw();
                }
            }
            WindowEvent::Focused(true) => {
                // WM_SETFOCUS to the window that gained macOS focus.
                let target = event_hwnd.unwrap_or(primary_hwnd);
                handle.post_message(target, input::WM_ACTIVATE, input::WA_ACTIVE, 0);
                handle.post_message(target, input::WM_SETFOCUS, 0, 0);
                // The user brought a minimized window back from the Dock.
                if handle
                    .window_style(target)
                    .is_some_and(|style| style & input::WS_MINIMIZE != 0)
                {
                    handle.post_message(target, input::WM_SYSCOMMAND, input::SC_RESTORE, 0);
                }
                // Focus is back: restore the guest's pointer wish (it may have
                // been forced visible by the focus loss below).
                self.focused_window = Some(window_id);
                tracing::debug!(
                    target: "wiegui",
                    window_id = ?window_id,
                    hwnd = target,
                    "host window focus gained"
                );
                self.sync_cursor_visibility();
                // macOS has ONE global menu bar: swap it to the newly focused
                // guest window's menu. Best-effort — the guest may not have
                // processed WM_SETFOCUS yet (its SetFocus lands
                // asynchronously), so this may read the previous focus; the
                // per-Frame sync corrects it as soon as the guest repaints
                // (focus rect/caret), and the cheap Vec compare makes a stale
                // read a no-op.
                #[cfg(target_os = "macos")]
                self.sync_menu_bar();
            }
            WindowEvent::Focused(false) => {
                let target = event_hwnd.unwrap_or(primary_hwnd);
                handle.post_message(target, input::WM_ACTIVATE, input::WA_INACTIVE, 0);
                handle.post_message(target, input::WM_KILLFOCUS, 0, 0);
                // Their release goes to the next app: without this a Cmd+Tab
                // leaves Ctrl stuck down.
                for vk in self.held_keys.drain(..) {
                    handle.set_key_state(vk, false);
                }
                // Force the pointer visible: a hidden system pointer over an
                // unfocused window is a macOS usability trap (nothing on
                // screen shows where it is), and the guest's wish is restored
                // by the next focus gain.
                if self.focused_window == Some(window_id) {
                    self.focused_window = None;
                }
                tracing::debug!(
                    target: "wiegui",
                    window_id = ?window_id,
                    hwnd = target,
                    "host window focus lost: cursor forced visible"
                );
                self.sync_cursor_visibility();
            }
            WindowEvent::Resized(_) => {
                let Some(rt) = self.windows.get_mut(&window_id) else {
                    return;
                };
                // The size now, not the event's: a change of frame passes
                // through sizes the guest must not hear of.
                let size = rt.window.inner_size();
                tracing::debug!(
                    "Resized event: {}x{} window={window_id:?}",
                    size.width,
                    size.height,
                );
                // Keep the layer sized to the window's physical size. This is
                // purely the host surface — the guest-visible WM_SIZE
                // bookkeeping below is untouched.
                if let Some(presenter) = rt.surface.as_mut() {
                    presenter.resize(size.width.max(1), size.height.max(1));
                }
                #[cfg(target_os = "macos")]
                super::chrome::round_corners(&rt.window, rt.frame, rt.fullscreen);
                // The guest lays out at every step of the drag, as on Windows;
                // the queue keeps only the newest size, so a slow guest skips
                // the steps in between. Guest sizes are LOGICAL 96-DPI.
                let size = input::physical_size_to_dimension(
                    size.width.max(1),
                    size.height.max(1),
                    rt.scale_factor,
                );
                if rt.last_sent_size != Some(size) {
                    rt.last_sent_size = Some(size);
                    let hwnd = rt.hwnd;
                    // Together with the post, so that GetClientRect matches the
                    // size the guest is about to recreate its DIB at.
                    handle.resize_window(hwnd, size);
                    handle.post_message(
                        hwnd.as_u64(),
                        input::WM_SIZE,
                        HOST_GEOMETRY_WPARAM,
                        input::size_to_wm_size_lparam(size),
                    );
                    handle.post_message(hwnd.as_u64(), input::WM_PAINT, 0, 0);
                    tracing::debug!("WM_SIZE {}x{}", size.width, size.height);
                }
            }
            _ => {}
        }
    }
}
