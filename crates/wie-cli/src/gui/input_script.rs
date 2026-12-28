//! Scripted input driver: drives a GUI guest with a line-based input script.
//!
//! Acceptance automation needs to type text, press keys, and activate menu
//! items without a human at the keyboard (`run_micro` does not inject
//! `WIE_SELFTEST` and real guests like notepad have no self-test mode). This
//! module parses a small script and posts the same guest-visible messages the
//! winit keyboard path produces (WM_KEYDOWN/WM_CHAR/WM_COMMAND), on a timed
//! schedule, from a background thread.
//!
//! Script format (blank lines and `#` comments are skipped):
//!   sleep <ms>                  wait before the next step
//!   key <vk> [shift|ctrl]       press+release a VK (hex `0x..` or decimal)
//!   keydown <vk> / keyup <vk>   press / release one VK and leave it held, so
//!                               a guest that POLLS the keyboard state
//!                               (`GetKeyState`, `SDL_GetKeyboardState`) sees
//!                               the key down across its next frame
//!   type <text>                 type text (WM_CHAR per char, with key down/up)
//!   enter                       type a carriage return the same way
//!   click <x> <y>               left-click at logical client (x, y)
//!   rclick <x> <y>              right-click
//!   move <x> <y>                move the pointer
//!   wheel <x> <y> <notches>     turn the wheel over (x, y); positive is up
//!   resize <w> <h>              give the main window this logical client size
//!   pick <host path or button>  answer the next native file panel, alert or menu
//!   winmove <x> <y>             move the main window to this logical position
//!   restore                     bring the main window back from the Dock
//!   menu <id>                   post WM_COMMAND with the item id (hex or decimal)
//!   close                       post WM_CLOSE, like clicking the window's
//!                               close button (`CloseRequested` in the winit path)
//!   quit                        choose Quit in the app menu, like Cmd+Q

use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use wie_runtime::host::SurfaceFrame;
use wie_runtime::{GuestHandle, Side};
use winit::event_loop::EventLoopProxy;

use super::app::{FrontHandle, ScriptWindow, WieEvent};
use super::input;

/// One parsed script line.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ScriptStep {
    /// Answer the next native panel with this host path, or the next task
    /// dialog with the button of this label, without showing it.
    Pick(String),
    /// Wait `ms` before the next step.
    Sleep(u64),
    /// Press and release one virtual key, holding Shift/Ctrl around it.
    Key { vk: u16, shift: bool, ctrl: bool },
    /// Press one virtual key and leave it held (paired with [`Self::KeyUp`]).
    KeyDown(u16),
    /// Release one virtual key pressed by [`Self::KeyDown`].
    KeyUp(u16),
    /// Type text: one WM_CHAR per character.
    Type(String),
    /// Post WM_COMMAND with the menu item id in wParam's low word.
    Menu(u32),
    /// Post WM_CLOSE to the guest's visible top-level window — the button the
    /// `CloseRequested` arm of the winit path stands in for.
    Close,
    /// Choose the app menu's Quit item, like Cmd+Q.
    Quit,
    /// Left-click at logical client (x, y): hit-test via `window_at`, then
    /// post WM_LBUTTONDOWN + WM_LBUTTONUP (the winit MouseInput path).
    Click { x: u32, y: u32 },
    /// Double left-click, same path as [`Self::Click`].
    DoubleClick { x: u32, y: u32 },
    /// Right-click, same path as [`Self::Click`].
    RightClick { x: u32, y: u32 },
    /// Move the pointer to logical client (x, y).
    Move { x: u32, y: u32 },
    /// Press the left button at `from`, move to `to`, release there.
    Drag { from: (u32, u32), to: (u32, u32) },
    /// Turn the wheel by `notches` (positive scrolls up) over (x, y).
    Wheel { x: u32, y: u32, notches: i16 },
    /// Resize, move or restore the main host window.
    Window(ScriptWindow),
    /// Dump the current published owner frame to a BMP (BMP-script oracle for
    /// real-window rendering regression checks).
    Snapshot(String),
}

/// Message-posting sink the script interpreter drives. [`GuestHandle`] is the
/// real implementation; tests use a recording fake to assert the exact
/// message sequence the guest will observe.
pub(crate) trait InputSink {
    /// Update one virtual key's pressed state in the guest keyboard-state
    /// table (see [`GuestHandle::set_key_state`]).
    fn set_key_state(&self, vk: u16, pressed: bool);
    /// Enqueue one Win32 message to `hwnd` (see [`GuestHandle::post_message`]).
    fn post_message(&self, hwnd: u64, msg: u32, wparam: u64, lparam: u64);
}

impl InputSink for GuestHandle {
    fn set_key_state(&self, vk: u16, pressed: bool) {
        self.set_key_state(vk, pressed);
    }

    fn post_message(&self, hwnd: u64, msg: u32, wparam: u64, lparam: u64) {
        // As a pressed key does: games read WM_INPUT, not WM_KEYDOWN.
        if matches!(msg, input::WM_KEYDOWN | input::WM_KEYUP)
            && let Ok(vk) = u16::try_from(wparam)
        {
            self.post_raw_keyboard(hwnd, Some(hwnd), vk, msg == input::WM_KEYDOWN, msg);
            if self.legacy_keyboard_input_excluded(hwnd) {
                return;
            }
        }
        self.post_message(hwnd, msg, wparam, lparam);
    }
}

/// Parse a script document into steps.
///
/// Lines are processed one at a time; blank lines and `#` comments are
/// skipped. A bad line fails the whole parse so a typo'd acceptance script
/// errors before the guest starts.
pub(crate) fn parse_script(text: &str) -> Result<Vec<ScriptStep>> {
    let mut steps = Vec::new();
    for (index, raw) in text.lines().enumerate() {
        let line = strip_inline_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        let what = || format!("input script line {} ({raw:?})", index + 1);
        let (cmd, rest) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        // `rest` keeps the separator whitespace from split_once; trim only the
        // leading part so `type` text preserves interior spaces.
        let rest = rest.trim_start();
        match cmd {
            "sleep" => {
                let millis = parse_u64(rest).with_context(what)?;
                steps.push(ScriptStep::Sleep(millis));
            }
            "key" => {
                let mut parts = rest.split_whitespace();
                let vk_raw = parts.next().with_context(what)?;
                let vk = parse_vk(vk_raw).with_context(what)?;
                let mut shift = false;
                let mut ctrl = false;
                for modifier in parts {
                    match modifier {
                        "shift" => shift = true,
                        "ctrl" => ctrl = true,
                        other => {
                            bail!(
                                "{}: unknown key modifier {other:?} (expected shift|ctrl)",
                                what()
                            )
                        }
                    }
                }
                steps.push(ScriptStep::Key { vk, shift, ctrl });
            }
            "keydown" => {
                let vk = parse_vk(rest).with_context(what)?;
                steps.push(ScriptStep::KeyDown(vk));
            }
            "keyup" => {
                let vk = parse_vk(rest).with_context(what)?;
                steps.push(ScriptStep::KeyUp(vk));
            }
            "type" => {
                // `rest` is everything after the command and its separating
                // whitespace; interior spaces are preserved as typed text.
                steps.push(ScriptStep::Type(rest.to_owned()));
            }
            "enter" => steps.push(ScriptStep::Type("\r".to_owned())),
            "close" => {
                if !rest.is_empty() {
                    bail!("{}: `close` takes no arguments", what());
                }
                steps.push(ScriptStep::Close);
            }
            "quit" => steps.push(ScriptStep::Quit),
            "menu" => {
                let id = parse_u64(rest).with_context(what)?;
                let id = u32::try_from(id)
                    .map_err(|_| anyhow!("{}: menu id {id} out of range", what()))?;
                steps.push(ScriptStep::Menu(id));
            }
            "click" | "dclick" | "rclick" | "move" | "resize" | "winmove" => {
                let mut parts = rest.split_whitespace();
                let x = parse_u32(parts.next().with_context(what)?).with_context(what)?;
                let y = parse_u32(parts.next().with_context(what)?).with_context(what)?;
                steps.push(match cmd {
                    "click" => ScriptStep::Click { x, y },
                    "dclick" => ScriptStep::DoubleClick { x, y },
                    "rclick" => ScriptStep::RightClick { x, y },
                    "move" => ScriptStep::Move { x, y },
                    "winmove" => ScriptStep::Window(ScriptWindow::MoveTo { x, y }),
                    _ => ScriptStep::Window(ScriptWindow::Resize {
                        width: x,
                        height: y,
                    }),
                });
            }
            "drag" => {
                let mut parts = rest.split_whitespace();
                let mut next = || parse_u32(parts.next().with_context(what)?).with_context(what);
                steps.push(ScriptStep::Drag {
                    from: (next()?, next()?),
                    to: (next()?, next()?),
                });
            }
            "pick" => steps.push(ScriptStep::Pick(rest.to_owned())),
            "restore" => steps.push(ScriptStep::Window(ScriptWindow::Restore)),
            "wheel" => {
                let mut parts = rest.split_whitespace();
                let x = parse_u32(parts.next().with_context(what)?).with_context(what)?;
                let y = parse_u32(parts.next().with_context(what)?).with_context(what)?;
                let notches = parts.next().with_context(what)?;
                let notches = notches
                    .parse::<i16>()
                    .map_err(|e| anyhow!("{}: invalid notch count {notches:?}: {e}", what()))?;
                steps.push(ScriptStep::Wheel { x, y, notches });
            }
            "snapshot" => {
                steps.push(ScriptStep::Snapshot(rest.to_owned()));
            }
            other => {
                bail!(
                    "{}: unknown command {other:?} (expected sleep|key|keydown|keyup|type|enter|menu|close|quit|click|rclick|move|wheel|resize|winmove|restore|pick|snapshot)",
                    what()
                );
            }
        }
    }
    Ok(steps)
}

/// Read and parse a script file, erroring with the path on I/O failure.
pub(crate) fn read_script(path: &Path) -> Result<Vec<ScriptStep>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read input script: {}", path.display()))?;
    parse_script(&text)
}

/// Resolve the script path: the explicit CLI flag wins; otherwise the
/// `WIE_INPUT_SCRIPT` environment variable (a path to a script file).
pub(crate) fn script_path(cli: Option<&Path>) -> Option<PathBuf> {
    cli.map(Path::to_path_buf)
}

/// Spawn the driver thread. The thread waits for the guest's first window
/// (up to [`FIRST_WINDOW_WAIT_SECS`] s), then executes `steps`, posting
/// messages on its own schedule.
///
/// The guest keeps running after the script ends — acceptance scripts must
/// drive the app to quit themselves (e.g. `type q` or `menu 2`).
pub(crate) fn spawn(
    front: FrontHandle,
    proxy: EventLoopProxy<WieEvent>,
    steps: Vec<ScriptStep>,
) -> Result<()> {
    thread::Builder::new()
        .name("wie-input-script".into())
        .spawn(move || {
            let Some(hwnd) = wait_for_window(&front_handle(&front)) else {
                tracing::warn!(
                    target: "wiegui",
                    "input script: guest window never appeared; script skipped"
                );
                return;
            };
            tracing::info!(target: "wiegui", steps = steps.len(), "input script: executing");
            execute_real_steps(&front, &proxy, hwnd, &steps);
            tracing::info!(target: "wiegui", "input script: finished");
        })
        .context("spawn input-script thread")?;
    Ok(())
}

/// Execute the steps against the guest, sleeping between timed steps.
#[cfg_attr(not(test), expect(dead_code))]
pub(crate) fn execute_script<S: InputSink>(sink: &S, hwnd: u64, steps: &[ScriptStep]) {
    for step in steps {
        match step {
            ScriptStep::Sleep(ms) => thread::sleep(Duration::from_millis(*ms)),
            ScriptStep::Key { vk, shift, ctrl } => post_key(sink, hwnd, *vk, *shift, *ctrl),
            ScriptStep::KeyDown(vk) => post_key_edge(sink, hwnd, *vk, true),
            ScriptStep::KeyUp(vk) => post_key_edge(sink, hwnd, *vk, false),
            ScriptStep::Type(text) => post_type(sink, hwnd, text),
            ScriptStep::Menu(id) => {
                sink.post_message(hwnd, input::WM_COMMAND, u64::from(*id), 0);
            }
            ScriptStep::Pick(answer) => super::file_dialog::script_answer(answer.clone()),
            ScriptStep::Close => sink.post_message(hwnd, input::WM_CLOSE, 0, 0),
            ScriptStep::Click { .. }
            | ScriptStep::DoubleClick { .. }
            | ScriptStep::RightClick { .. }
            | ScriptStep::Move { .. }
            | ScriptStep::Drag { .. }
            | ScriptStep::Wheel { .. }
            | ScriptStep::Window(_)
            | ScriptStep::Quit
            | ScriptStep::Snapshot(_) => {
                // GuestHandle-specific steps: the recording fake cannot
                // hit-test or read frames, so `spawn` drives them through
                // `execute_real_steps` instead; this arm keeps the shared
                // interpreter total for every step kind.
                let _ = (sink, hwnd);
            }
        }
    }
}

/// The process the user works in now.
fn front_handle(front: &FrontHandle) -> GuestHandle {
    front
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Execute steps against a live [`GuestHandle`], including the
/// `GuestHandle`-only `click` and `snapshot` steps, interleaved with the
/// shared steps.
fn execute_real_steps(
    front: &FrontHandle,
    proxy: &EventLoopProxy<WieEvent>,
    hwnd: u64,
    steps: &[ScriptStep],
) {
    for step in steps {
        tracing::debug!(target: "wiegui", ?step, "input script step");
        let handle = &front_handle(front);
        match step {
            ScriptStep::Sleep(ms) => thread::sleep(Duration::from_millis(*ms)),
            ScriptStep::Key { vk, shift, ctrl } => {
                let keys = key_target(handle, hwnd);
                post_key(handle, keys, *vk, *shift, *ctrl);
            }
            ScriptStep::Type(text) => {
                let keys = key_target(handle, hwnd);
                post_type(handle, keys, text);
            }
            ScriptStep::KeyDown(vk) => {
                let keys = key_target(handle, hwnd);
                post_key_edge(handle, keys, *vk, true);
            }
            ScriptStep::KeyUp(vk) => {
                let keys = key_target(handle, hwnd);
                post_key_edge(handle, keys, *vk, false);
            }
            ScriptStep::Menu(id) => {
                handle.post_message(hwnd, input::WM_COMMAND, u64::from(*id), 0);
            }
            ScriptStep::Pick(answer) => super::file_dialog::script_answer(answer.clone()),
            ScriptStep::Close => {
                // The close BUTTON belongs to a visible window, so this
                // resolves its target the same way a key does.
                let target = key_target(handle, hwnd);
                tracing::info!(target: "wiegui", "close -> WM_CLOSE to hwnd {target}");
                handle.post_message(target, input::WM_CLOSE, 0, 0);
            }
            ScriptStep::Quit => {
                drop(proxy.send_event(WieEvent::Quit));
            }
            ScriptStep::Click { x, y } => post_click(handle, *x, *y, false),
            ScriptStep::DoubleClick { x, y } => {
                post_click(handle, *x, *y, false);
                if let Some((target, rx, ry)) = pointer_target(handle, *x, *y) {
                    let held = input::MK_LBUTTON;
                    post_pointer(handle, target, input::WM_LBUTTONDBLCLK, held, rx, ry);
                    post_pointer(handle, target, input::WM_LBUTTONUP, 0, rx, ry);
                }
            }
            ScriptStep::RightClick { x, y } => post_click(handle, *x, *y, true),
            ScriptStep::Move { x, y } => {
                if let Some((target, rx, ry)) = pointer_target(handle, *x, *y) {
                    post_pointer(handle, target, input::WM_MOUSEMOVE, 0, rx, ry);
                }
            }
            ScriptStep::Drag { from, to } => post_drag(handle, *from, *to),
            ScriptStep::Wheel { x, y, notches } => post_wheel(handle, *x, *y, *notches),
            ScriptStep::Window(change) => {
                tracing::info!(target: "wiegui", ?change, "host window");
                drop(proxy.send_event(WieEvent::ScriptWindow(*change)));
            }
            ScriptStep::Snapshot(path) => {
                // The first window need not be the one that draws: Chromium's
                // is a message window.
                let frame = handle
                    .visible_top_level_window()
                    .and_then(|top| handle.take_frame(top))
                    .or_else(|| handle.take_latest_frame());
                let Some(frame) = frame else {
                    tracing::warn!(target: "wiegui", "snapshot: no frame");
                    continue;
                };
                // A failed snapshot is a scripting miss, not a reason to take
                // the guest window down: warn and keep driving the script, the
                // same way the two arms above do. (`clippy::expect_used` is
                // denied in this crate's production code.)
                let file = match std::fs::File::create(path) {
                    Ok(file) => file,
                    Err(error) => {
                        tracing::warn!(target: "wiegui", "snapshot {path}: {error}");
                        continue;
                    }
                };
                let mut writer = std::io::BufWriter::new(file);
                // A guest GPU frame has no CPU pixels until they are asked for.
                let mut pixels = frame.cpu_pixels().to_vec();
                draw_windows_above(handle, &frame, &mut pixels);
                if let Err(error) = crate::bmp::write_bmp(
                    &mut writer,
                    frame.width,
                    frame.height,
                    frame.stride,
                    &pixels,
                ) {
                    tracing::warn!(target: "wiegui", "snapshot bmp {path}: {error}");
                    continue;
                }
                tracing::info!(target: "wiegui", "snapshot written to {path}");
            }
        }
    }
}

/// The window at client (x, y) of the visible top-level, with the point in that
/// window's own coordinates.
///
/// A menu or dialog on top of that window takes the point, as it would take a
/// human's click. Rooted at a window a human would point at, not the first one
/// created: Chromium's first is a message window. Also moves the guest's pointer
/// there — a guest may ask `GetCursorPos` instead of reading the message.
fn pointer_target(handle: &GuestHandle, x: u32, y: u32) -> Option<(u64, u32, u32)> {
    let (screen_x, screen_y) = screen_point(handle, x, y);
    handle.set_cursor_pos(screen_x, screen_y);
    let top = handle
        .visible_top_levels()
        .into_iter()
        .rev()
        .map(|(hwnd, left, top, width, height)| {
            let (rx, ry) = (screen_x.saturating_sub(left), screen_y.saturating_sub(top));
            (hwnd, rx, ry, width, height)
        })
        .find(|&(_, rx, ry, width, height)| rx >= 0 && ry >= 0 && rx < width && ry < height);
    let hit = match top {
        Some((hwnd, rx, ry, ..)) => handle.window_at_in(hwnd, rx, ry),
        None => handle.window_at(i32::try_from(x).ok()?, i32::try_from(y).ok()?),
    };
    if hit.is_none() {
        tracing::warn!(target: "wiegui", "pointer: no window at ({x},{y})");
    }
    hit
}

/// Complete the `pixels` of the visible top-level's `frame` with its child
/// windows and with the menus and dialogs that are on top of it, so a snapshot
/// shows what a click would hit.
fn draw_windows_above(handle: &GuestHandle, frame: &SurfaceFrame, pixels: &mut [u32]) {
    let Some(base) = handle.visible_top_level_window() else {
        return;
    };
    let (base_x, base_y) = handle.top_level_origin(base).unwrap_or((0, 0));
    let shown = handle.visible_top_levels();
    let from_base = shown.iter().skip_while(|(hwnd, ..)| *hwnd != base);
    for &(hwnd, left, top, ..) in from_base {
        let (left, top) = (left.saturating_sub(base_x), top.saturating_sub(base_y));
        if hwnd != base
            && let Some(over) = handle.take_frame(hwnd)
        {
            draw_over(frame, pixels, &over, left, top);
        }
        for child in handle.child_frames(hwnd) {
            let (x, y) = (left.saturating_add(child.x), top.saturating_add(child.y));
            draw_over(frame, pixels, &child.frame, x, y);
        }
    }
}

/// Draw `over` into the `pixels` of `frame`, with its corner at `(left, top)`.
fn draw_over(frame: &SurfaceFrame, pixels: &mut [u32], over: &SurfaceFrame, left: i32, top: i32) {
    let source = over.cpu_pixels();
    for (row, line) in source.chunks_exact(over.stride.max(1) as usize).enumerate() {
        let y = i64::from(top) + row as i64;
        if y < 0 || y >= i64::from(frame.height) {
            continue;
        }
        for (column, pixel) in line.iter().take(over.width as usize).enumerate() {
            let x = i64::from(left) + column as i64;
            if x < 0 || x >= i64::from(frame.width) {
                continue;
            }
            let at = (y * i64::from(frame.stride) + x) as usize;
            if let Some(slot) = pixels.get_mut(at) {
                *slot = *pixel;
            }
        }
    }
}

/// Client (x, y) of the visible top-level in guest screen coordinates.
fn screen_point(handle: &GuestHandle, x: u32, y: u32) -> (i32, i32) {
    let (left, top) = handle
        .visible_top_level_window()
        .and_then(|top| handle.top_level_origin(top))
        .unwrap_or((0, 0));
    (
        left.saturating_add(i32::try_from(x).unwrap_or(0)),
        top.saturating_add(i32::try_from(y).unwrap_or(0)),
    )
}

/// Post one mouse message at client (rx, ry) of `target`, after the
/// `WM_SETCURSOR` the winit path sends too: without it the guest never gets to
/// select (or hide) its cursor.
fn post_pointer(handle: &GuestHandle, target: u64, message: u32, keys: u16, rx: u32, ry: u32) {
    handle.post_message(
        target,
        input::WM_SETCURSOR,
        target,
        input::make_lparam(input::HTCLIENT, u16::try_from(message).unwrap_or(0)),
    );
    handle.post_message_at(
        target,
        message,
        u64::from(keys),
        u64::from((ry << 16) | rx),
        i32::try_from(rx).unwrap_or(0),
        i32::try_from(ry).unwrap_or(0),
    );
}

/// Press and release a button at client (x, y).
fn post_click(handle: &GuestHandle, x: u32, y: u32, right: bool) {
    let Some((target, rx, ry)) = pointer_target(handle, x, y) else {
        return;
    };
    let (down, up, held) = if right {
        (
            input::WM_RBUTTONDOWN,
            input::WM_RBUTTONUP,
            input::MK_RBUTTON,
        )
    } else {
        (
            input::WM_LBUTTONDOWN,
            input::WM_LBUTTONUP,
            input::MK_LBUTTON,
        )
    };
    post_pointer(handle, target, down, held, rx, ry);
    post_pointer(handle, target, up, 0, rx, ry);
    tracing::info!(target: "wiegui", right, "click ({x},{y}) -> hwnd {target}");
}

/// Drag with the left button from one client point to another.
fn post_drag(handle: &GuestHandle, from: (u32, u32), to: (u32, u32)) {
    // A hand passes through many points: a guest may add up what each move
    // changes, so one move alone is only its starting point.
    let middle = (from.0.midpoint(to.0), from.1.midpoint(to.1));
    for (message, held, (x, y)) in [
        (input::WM_LBUTTONDOWN, input::MK_LBUTTON, from),
        (input::WM_MOUSEMOVE, input::MK_LBUTTON, middle),
        (input::WM_MOUSEMOVE, input::MK_LBUTTON, to),
        (input::WM_LBUTTONUP, 0, to),
    ] {
        let Some((target, rx, ry)) = pointer_target(handle, x, y) else {
            return;
        };
        // A guest may poll the button instead of reading the message.
        handle.set_mouse_buttons(held);
        post_pointer(handle, target, message, held, rx, ry);
        // The guest acts on the press before it can tell a drag from a click.
        thread::sleep(Duration::from_millis(500));
    }
    tracing::info!(target: "wiegui", ?from, ?to, "drag");
}

/// Turn the wheel over client (x, y). Like the winit path: one message per
/// notch to the window there, with the pointer in screen coordinates.
fn post_wheel(handle: &GuestHandle, x: u32, y: u32, notches: i16) {
    let Some((target, ..)) = pointer_target(handle, x, y) else {
        return;
    };
    let (screen_x, screen_y) = screen_point(handle, x, y);
    let delta: i16 = if notches < 0 { -120 } else { 120 };
    for _ in 0..notches.unsigned_abs() {
        handle.post_message_at(
            target,
            input::WM_MOUSEWHEEL,
            input::make_wparam(0, delta as u16),
            input::make_lparam(screen_x as u16, screen_y as u16),
            screen_x,
            screen_y,
        );
    }
    tracing::info!(target: "wiegui", "wheel ({x},{y}) {notches} -> hwnd {target}");
}

/// The window a `key` / `type` step addresses: the guest's FOCUS window, which
/// is where Windows delivers keyboard input.
///
/// Resolved per step, not once per script: a script that sleeps before its
/// first key must pick up the focus the guest acquired in the meantime (SDL
/// creates its 640x480 input-catcher window, then its real window, and only
/// then does any window take focus).
///
/// With no focus window — a guest that never calls `SetFocus`, which SDL2's
/// Windows backend never does for a top-level — the fallback is the visible
/// top-level window, NOT [`GuestHandle::first_guest_window_handle`]: SDL's
/// helper window is created first and a key posted there is read by nobody
/// (SDL's window proc looks its own data up per HWND and the helper has none).
fn key_target(handle: &GuestHandle, fallback: u64) -> u64 {
    handle
        .focus_window()
        .or_else(|| handle.visible_top_level_window())
        .unwrap_or(fallback)
}

/// Post a full key press/release for `vk`, with optional Shift/Ctrl held.
///
/// Windows delivers modifier key-downs before the main key (Shift first) and
/// releases them in reverse order after the main key-up; the key-state table
/// updates bracket the matching messages so GetKeyState/GetAsyncKeyState see
/// the held modifier while the main key is down. No WM_CHAR is posted — `key`
/// is a raw key press, `type` produces characters.
///
/// The `lParam`s come from [`input::key_lparam`], so the script sees the same
/// scan codes a human keypress produces — a guest that reads key codes rather
/// than WM_CHAR text reacts to a scripted key exactly as it does to a real one.
fn post_key<S: InputSink>(sink: &S, hwnd: u64, vk: u16, shift: bool, ctrl: bool) {
    const VK_SHIFT: u16 = 0x10;
    const VK_CONTROL: u16 = 0x11;
    if shift {
        sink.set_key_state(VK_SHIFT, true);
        sink.post_message(
            hwnd,
            input::WM_KEYDOWN,
            u64::from(VK_SHIFT),
            input::key_lparam(VK_SHIFT, Side::Left, true),
        );
    }
    if ctrl {
        sink.set_key_state(VK_CONTROL, true);
        sink.post_message(
            hwnd,
            input::WM_KEYDOWN,
            u64::from(VK_CONTROL),
            input::key_lparam(VK_CONTROL, Side::Left, true),
        );
    }
    sink.set_key_state(vk, true);
    sink.post_message(
        hwnd,
        input::WM_KEYDOWN,
        u64::from(vk),
        input::key_lparam(vk, Side::Left, true),
    );
    sink.set_key_state(vk, false);
    sink.post_message(
        hwnd,
        input::WM_KEYUP,
        u64::from(vk),
        input::key_lparam(vk, Side::Left, false),
    );
    if ctrl {
        sink.post_message(
            hwnd,
            input::WM_KEYUP,
            u64::from(VK_CONTROL),
            input::key_lparam(VK_CONTROL, Side::Left, false),
        );
        sink.set_key_state(VK_CONTROL, false);
    }
    if shift {
        sink.post_message(
            hwnd,
            input::WM_KEYUP,
            u64::from(VK_SHIFT),
            input::key_lparam(VK_SHIFT, Side::Left, false),
        );
        sink.set_key_state(VK_SHIFT, false);
    }
}

/// Post ONE edge of `vk` — the half of [`post_key`] that `keydown` / `keyup`
/// expose separately, for a guest that reads the keyboard state across frames
/// rather than reacting to the key message itself.
fn post_key_edge<S: InputSink>(sink: &S, hwnd: u64, vk: u16, pressed: bool) {
    sink.set_key_state(vk, pressed);
    sink.post_message(
        hwnd,
        if pressed {
            input::WM_KEYDOWN
        } else {
            input::WM_KEYUP
        },
        u64::from(vk),
        input::key_lparam(vk, Side::Left, pressed),
    );
}

/// Type `text`: one WM_CHAR per character, bracketed by WM_KEYDOWN/WM_KEYUP
/// with the char's base VK — the same shape the winit keyboard path posts
/// (KEYDOWN → CHAR → KEYUP per key). Characters without a VK (e.g. UTF-8
/// beyond Latin-1) post WM_CHAR alone.
fn post_type<S: InputSink>(sink: &S, hwnd: u64, text: &str) {
    for c in text.chars() {
        let vk = vk_from_char(c);
        let mut key = 0;
        if vk != 0 {
            sink.set_key_state(vk, true);
            key = input::key_lparam(vk, Side::Left, true);
            sink.post_message(hwnd, input::WM_KEYDOWN, u64::from(vk), key);
        }
        // Firefox drops a character that names another key than its press.
        sink.post_message(hwnd, input::WM_CHAR, u64::from(u32::from(c)), key);
        if vk != 0 {
            sink.set_key_state(vk, false);
            sink.post_message(
                hwnd,
                input::WM_KEYUP,
                u64::from(vk),
                input::key_lparam(vk, Side::Left, false),
            );
        }
    }
}

/// Best-effort VK for a typed character (0 when none applies — the char is
/// then posted as WM_CHAR only).
fn vk_from_char(c: char) -> u16 {
    match c {
        'a'..='z' | 'A'..='Z' => {
            // VK_A..VK_Z are contiguous starting at 0x41; letters share one
            // VK regardless of case (the WM_CHAR carries the case).
            u16::try_from(u32::from(c) & 0x1F).map_or(0, |v| v.wrapping_add(0x40))
        }
        '0'..='9' => u16::try_from(u32::from(c) & 0x0F).map_or(0, |v| v.wrapping_add(0x30)),
        ' ' => 0x20,
        '\t' => 0x09,
        '\n' | '\r' => 0x0D,
        ';' => 0xBA,
        '=' => 0xBB,
        ',' => 0xBC,
        '-' => 0xBD,
        '.' => 0xBE,
        '/' => 0xBF,
        '`' => 0xC0,
        '[' => 0xDB,
        '\\' => 0xDC,
        ']' => 0xDD,
        '\'' => 0xDE,
        _ => 0,
    }
}

/// How long the script driver waits for the guest's first window before giving
/// up and skipping the script.
const FIRST_WINDOW_WAIT_SECS: u64 = 30;
/// How often the wait polls the window tree.
const FIRST_WINDOW_POLL_MS: u64 = 10;

/// Wait up to [`FIRST_WINDOW_WAIT_SECS`] for the guest to create its first
/// window, polling the window tree every [`FIRST_WINDOW_POLL_MS`]. Returns
/// `None` on timeout so the caller can skip the script instead of posting into
/// a void.
fn wait_for_window(handle: &GuestHandle) -> Option<u64> {
    let deadline = Instant::now() + Duration::from_secs(FIRST_WINDOW_WAIT_SECS);
    while Instant::now() < deadline {
        if let Some(hwnd) = handle.first_guest_window_handle() {
            return Some(hwnd);
        }
        thread::sleep(Duration::from_millis(FIRST_WINDOW_POLL_MS));
    }
    None
}

/// Strip an inline `#` comment — a `#` that starts a whitespace-delimited
/// token or the line itself. A `#` glued to a word (e.g. `a#b`) stays in the
/// text so `type` can type it.
fn strip_inline_comment(line: &str) -> &str {
    let Some(idx) = line.find('#') else {
        return line;
    };
    let starts_token = idx == 0 || line[..idx].ends_with(char::is_whitespace);
    if starts_token { &line[..idx] } else { line }
}

/// Parse an unsigned integer, accepting hex (`0x..`) or decimal.
fn parse_u64(s: &str) -> Result<u64> {
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).map_err(|e| anyhow!("invalid hex number {s:?}: {e}"))
    } else {
        s.parse::<u64>()
            .map_err(|e| anyhow!("invalid number {s:?}: {e}"))
    }
}

/// Parse a coordinate or size, range-checked to 32 bits.
fn parse_u32(s: &str) -> Result<u32> {
    let value = parse_u64(s)?;
    u32::try_from(value).map_err(|_| anyhow!("{value} out of range"))
}

/// Parse a VK code (hex `0x41` or decimal `65`), range-checked to 8 bits.
fn parse_vk(s: &str) -> Result<u16> {
    let value = parse_u64(s)?;
    u8::try_from(value)
        .map(u16::from)
        .map_err(|_| anyhow!("VK code {value} out of range (0..=255)"))
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    /// Recording sink: captures every key-state write and posted message.
    #[derive(Debug, Default)]
    struct RecordingSink {
        events: std::cell::RefCell<Vec<Recorded>>,
        /// Every posted `lParam`, in post order — the key-message packing is
        /// asserted separately from the message sequence.
        lparams: std::cell::RefCell<Vec<u64>>,
    }

    #[derive(Debug, PartialEq, Clone)]
    enum Recorded {
        KeyState(u16, bool),
        Post(u32, u64),
    }

    impl InputSink for RecordingSink {
        fn set_key_state(&self, vk: u16, pressed: bool) {
            self.events
                .borrow_mut()
                .push(Recorded::KeyState(vk, pressed));
        }

        fn post_message(&self, _hwnd: u64, msg: u32, wparam: u64, lparam: u64) {
            self.events.borrow_mut().push(Recorded::Post(msg, wparam));
            self.lparams.borrow_mut().push(lparam);
        }
    }

    impl RecordingSink {
        fn events(&self) -> Vec<Recorded> {
            self.events.borrow().clone()
        }

        fn lparams(&self) -> Vec<u64> {
            self.lparams.borrow().clone()
        }
    }

    #[test]
    fn parse_full_script_all_commands_and_comments() {
        let script = "\
# drive the demo: type, apply, exit
sleep 500
key 0x41 ctrl     # ctrl+a
key 65
type hello world
menu 2

type q
";
        let steps = parse_script(script).expect("parse");
        assert_eq!(
            steps,
            vec![
                ScriptStep::Sleep(500),
                ScriptStep::Key {
                    vk: 0x41,
                    shift: false,
                    ctrl: true
                },
                ScriptStep::Key {
                    vk: 0x41,
                    shift: false,
                    ctrl: false
                },
                ScriptStep::Type("hello world".to_owned()),
                ScriptStep::Menu(2),
                ScriptStep::Type("q".to_owned()),
            ]
        );
    }

    #[test]
    fn parse_type_preserves_interior_spaces() {
        let steps = parse_script("type  hello   world \n").expect("parse");
        assert_eq!(steps, vec![ScriptStep::Type("hello   world".to_owned())]);
    }

    #[test]
    fn parse_quit() {
        assert_eq!(parse_script("quit\n").expect("parse"), [ScriptStep::Quit]);
    }

    #[test]
    fn parse_hex_and_decimal_menu_ids() {
        let steps = parse_script("menu 0x10\nmenu 16\n").expect("parse");
        assert_eq!(steps, vec![ScriptStep::Menu(0x10), ScriptStep::Menu(16)]);
    }

    #[test]
    fn parse_keydown_and_keyup_split_one_press() {
        let steps = parse_script("keydown 0x1B\nsleep 500\nkeyup 27\n").expect("parse");
        assert_eq!(
            steps,
            vec![
                ScriptStep::KeyDown(0x1B),
                ScriptStep::Sleep(500),
                ScriptStep::KeyUp(0x1B),
            ]
        );
    }

    #[test]
    fn execute_keydown_holds_the_key_until_keyup() {
        let sink = RecordingSink::default();
        execute_script(
            &sink,
            0x1234,
            &[ScriptStep::KeyDown(0x59), ScriptStep::KeyUp(0x59)],
        );
        // The down edge leaves the key state set; only the up edge clears it,
        // which is the whole point (a guest polling the state must see it).
        assert_eq!(
            sink.events(),
            vec![
                Recorded::KeyState(0x59, true),
                Recorded::Post(input::WM_KEYDOWN, 0x59),
                Recorded::KeyState(0x59, false),
                Recorded::Post(input::WM_KEYUP, 0x59),
            ]
        );
    }

    #[test]
    fn parse_click_and_snapshot_commands() {
        let steps = parse_script("click 438 218\nsnapshot /tmp/frame.bmp\n").expect("parse");
        assert_eq!(
            steps,
            vec![
                ScriptStep::Click { x: 438, y: 218 },
                ScriptStep::Snapshot("/tmp/frame.bmp".to_owned()),
            ]
        );
    }

    #[test]
    fn parse_pointer_and_resize_commands() {
        let steps = parse_script(
            "rclick 4 5\nmove 6 7\nwheel 8 9 -3\nresize 900 600\nwinmove 5 40\nrestore\n",
        )
        .expect("parse");
        assert_eq!(
            steps,
            vec![
                ScriptStep::RightClick { x: 4, y: 5 },
                ScriptStep::Move { x: 6, y: 7 },
                ScriptStep::Wheel {
                    x: 8,
                    y: 9,
                    notches: -3
                },
                ScriptStep::Window(ScriptWindow::Resize {
                    width: 900,
                    height: 600
                }),
                ScriptStep::Window(ScriptWindow::MoveTo { x: 5, y: 40 }),
                ScriptStep::Window(ScriptWindow::Restore),
            ]
        );
        for bad in ["wheel 1 2\n", "wheel 1 2 x\n", "resize 900\n", "move\n"] {
            assert!(parse_script(bad).is_err(), "line {bad:?} should fail");
        }
    }

    #[test]
    fn parse_rejects_bad_click_lines() {
        for bad in ["click\n", "click 3\n", "click a b\n", "click -1 5\n"] {
            assert!(
                parse_script(bad).is_err(),
                "line {bad:?} should fail to parse"
            );
        }
    }

    #[test]
    fn parse_rejects_bad_lines() {
        for bad in [
            "bogus 3\n",
            "sleep\n",
            "sleep abc\n",
            "key\n",
            "key 0x1000\n",
            "key 0x41 alt\n",
            "menu 0x100000000\n",
            "close now\n",
        ] {
            assert!(
                parse_script(bad).is_err(),
                "line {bad:?} should fail to parse"
            );
        }
    }

    #[test]
    fn parse_empty_script_is_ok() {
        assert_eq!(parse_script("# nothing\n\n").expect("parse"), vec![]);
    }

    #[test]
    fn execute_key_with_ctrl_posts_modifier_bracketed_sequence() {
        let sink = RecordingSink::default();
        execute_script(
            &sink,
            0x1234,
            &[ScriptStep::Key {
                vk: 0x41,
                shift: false,
                ctrl: true,
            }],
        );
        // Shift-free ctrl+A: ctrl down, A down, A up, ctrl up — key state
        // writes bracket the matching messages.
        assert_eq!(
            sink.events(),
            vec![
                Recorded::KeyState(0x11, true),
                Recorded::Post(input::WM_KEYDOWN, 0x11),
                Recorded::KeyState(0x41, true),
                Recorded::Post(input::WM_KEYDOWN, 0x41),
                Recorded::KeyState(0x41, false),
                Recorded::Post(input::WM_KEYUP, 0x41),
                Recorded::Post(input::WM_KEYUP, 0x11),
                Recorded::KeyState(0x11, false),
            ]
        );
    }

    #[test]
    fn execute_key_with_shift_presses_shift_first_releases_last() {
        let sink = RecordingSink::default();
        execute_script(
            &sink,
            0x1234,
            &[ScriptStep::Key {
                vk: 0x41,
                shift: true,
                ctrl: false,
            }],
        );
        let events = sink.events();
        assert_eq!(events.first(), Some(&Recorded::KeyState(0x10, true)));
        assert_eq!(events.last(), Some(&Recorded::KeyState(0x10, false)));
        assert!(events.contains(&Recorded::Post(input::WM_KEYDOWN, 0x41)));
        assert!(events.contains(&Recorded::Post(input::WM_KEYUP, 0x41)));
    }

    #[test]
    fn execute_type_posts_keydown_char_keyup_per_char() {
        let sink = RecordingSink::default();
        execute_script(&sink, 0x1234, &[ScriptStep::Type("hi".to_owned())]);
        assert_eq!(
            sink.events(),
            vec![
                Recorded::KeyState(0x48, true),
                Recorded::Post(input::WM_KEYDOWN, 0x48),
                Recorded::Post(input::WM_CHAR, 0x68),
                Recorded::KeyState(0x48, false),
                Recorded::Post(input::WM_KEYUP, 0x48),
                Recorded::KeyState(0x49, true),
                Recorded::Post(input::WM_KEYDOWN, 0x49),
                Recorded::Post(input::WM_CHAR, 0x69),
                Recorded::KeyState(0x49, false),
                Recorded::Post(input::WM_KEYUP, 0x49),
            ]
        );
    }

    #[test]
    fn execute_menu_posts_wm_command() {
        let sink = RecordingSink::default();
        execute_script(&sink, 0x1234, &[ScriptStep::Menu(13)]);
        assert_eq!(sink.events(), vec![Recorded::Post(input::WM_COMMAND, 13)]);
    }

    #[test]
    fn execute_plain_key_posts_keydown_keyup_only() {
        let sink = RecordingSink::default();
        execute_script(
            &sink,
            0x1234,
            &[ScriptStep::Key {
                vk: 0x0D,
                shift: false,
                ctrl: false,
            }],
        );
        // Enter: no WM_CHAR — `key` posts a raw key, `type` produces chars.
        assert_eq!(
            sink.events(),
            vec![
                Recorded::KeyState(0x0D, true),
                Recorded::Post(input::WM_KEYDOWN, 0x0D),
                Recorded::KeyState(0x0D, false),
                Recorded::Post(input::WM_KEYUP, 0x0D),
            ]
        );
    }

    /// A scripted `key` carries the same scan-code `lParam` a human keypress
    /// does, so a guest that reads key codes (rather than WM_CHAR text) reacts
    /// to the script at all: `Y` is set-1 code 0x15, left arrow `E0 4B`, and a
    /// release adds bits 30 and 31.
    #[test]
    fn execute_key_posts_real_scan_codes() {
        let sink = RecordingSink::default();
        execute_script(
            &sink,
            0x1234,
            &[
                ScriptStep::Key {
                    vk: 0x59,
                    shift: false,
                    ctrl: false,
                },
                ScriptStep::Key {
                    vk: 0x25,
                    shift: false,
                    ctrl: false,
                },
            ],
        );
        assert_eq!(
            sink.lparams(),
            vec![0x0015_0001, 0xC015_0001, 0x014B_0001, 0xC14B_0001]
        );
    }

    /// `type` names the typed letter's scan code in all three messages: a
    /// `WM_CHAR` carries the `lParam` of its key press.
    #[test]
    fn execute_type_posts_scan_codes_for_the_typed_letter() {
        let sink = RecordingSink::default();
        execute_script(&sink, 0x1234, &[ScriptStep::Type("a".to_owned())]);
        assert_eq!(
            sink.lparams(),
            vec![0x001E_0001, 0x001E_0001, 0xC01E_0001],
            "keydown, WM_CHAR, keyup"
        );
    }
}
