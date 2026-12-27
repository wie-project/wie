//! Show state (minimized / maximized / restored) and the
//! `WM_WINDOWPOSCHANGED` → `WM_SIZE` / `WM_MOVE` chain.
//!
//! Windows announces every geometry change with `WM_WINDOWPOSCHANGED`, and
//! `DefWindowProc` is what turns it into `WM_SIZE` and `WM_MOVE`. A guest may
//! read either one (Chromium lays out on the former, most others on the
//! latter), so WIE sends the former and derives the latter the same way.

use super::class::{find_window, find_window_mut};
use crate::OuterReturn;
use crate::capability::PresentAccess;
use crate::guest_layout::WinWindowPos;
use crate::present::{HostShow, peer_windows};
use crate::state::WindowFlags;
use crate::user32::wm::WinMsg;
use crate::user32::{
    Context, GuestCallbackRequest, Result, WinApiControlSignal, WinApiState, with_typed_read,
    with_typed_write,
};

/// `WS_MINIMIZE` / `WS_MAXIMIZE` (winuser.h) — the style bits that *are* the
/// show state: `IsIconic` / `IsZoomed` read them.
pub(super) const WS_MINIMIZE: u32 = 0x2000_0000;
pub(super) const WS_MAXIMIZE: u32 = 0x0100_0000;

/// `WINDOWPOS.flags` (`SetWindowPos`) bits this module reads or sets.
pub(super) const SWP_NOSIZE: u32 = 0x0001;
pub(super) const SWP_NOMOVE: u32 = 0x0002;
pub(crate) const SWP_NOZORDER: u32 = 0x0004;
pub(crate) const SWP_NOACTIVATE: u32 = 0x0010;
/// The frame may have changed: the size is announced even when it did not, and
/// the guest is asked again who draws the caption.
pub(super) const SWP_FRAMECHANGED: u32 = 0x0020;

/// Marks a `WM_SIZE` / `WM_MOVE` the host queued for its native window. `wParam`
/// is at most a 32-bit value for these, so the bit cannot be a guest's own.
pub const HOST_GEOMETRY_WPARAM: u64 = 1 << 32;

/// What another process asked of a window with `SetWindowPos`, `ShowWindow` and
/// `SetForegroundWindow`: only the thread that owns it can do it. Past the 16-bit
/// range of Windows messages, so a guest cannot mean one of its own.
const WM_PEER_POSITION: u32 = 0xFFFF_0001;
const WM_PEER_SHOW: u32 = 0xFFFF_0002;
const WM_PEER_ACTIVATE: u32 = 0xFFFF_0003;

/// Ask the process that owns `window` to place it; `false` when none does.
pub(super) fn place_foreign_window(
    window: u64,
    caller: u32,
    (x, y, width, height): (i32, i32, i32, i32),
    flags: u32,
) -> bool {
    let rect = pack(x, y) | (pack(width, height) << 32);
    peer_windows::post(window, caller, WM_PEER_POSITION, u64::from(flags), rect)
}

/// `ShowWindow` on another process's window; `false` when it is not one.
pub(super) fn show_foreign_window(window: u64, caller: u32, command: u64) -> bool {
    peer_windows::post(window, caller, WM_PEER_SHOW, command, 0)
}

/// `SetForegroundWindow` on another process's window; `false` when it is not one.
pub(super) fn activate_foreign_window(window: u64, caller: u32) -> bool {
    peer_windows::post(window, caller, WM_PEER_ACTIVATE, 0, 0)
}

/// Dispatch of a request another process queued. `None` when `message` is not
/// one, else the callback it owes the guest, if any.
pub(crate) fn peer_request(
    state: &mut WinApiState,
    engine: &mut dyn wie_cpu::CpuEngine,
    window_handle: u64,
    message: u32,
    word_parameter: u64,
    long_parameter: u64,
) -> Result<Option<Option<WinApiControlSignal>>> {
    let done = OuterReturn::Fixed(0);
    let request = match message {
        WM_PEER_POSITION => {
            let half = |shift: u32| i32::from((long_parameter >> shift) as i16);
            // The stacking order is the host's, which keeps an owned window
            // above its owner.
            let flags = word_parameter as u32 | SWP_NOZORDER;
            let rect = (half(0), half(16), half(32), half(48));
            super::geom_ops::place_window(state, engine, window_handle, 0, rect, flags, done)?
        }
        WM_PEER_SHOW => super::show_window(state, engine, window_handle, word_parameter, 0)?,
        WM_PEER_ACTIVATE => {
            let _known = super::mgr::activate_window(state, window_handle)?;
            None
        }
        _ => return Ok(None),
    };
    Ok(Some(request.map(Into::into)))
}

/// Guest `WINDOWPOS` / `NCCALCSIZE_PARAMS` buffers, used in turn. The struct only has to outlive its
/// own message, and nesting (a `SetWindowPos` inside `WM_WINDOWPOSCHANGED`)
/// stays far below this depth.
const WINDOWPOS_SLOTS: u64 = 16;
const WINDOWPOS_SLOT_SIZE: u64 = 0x40;

/// `WM_SIZE` `wParam`: `SIZE_RESTORED` / `SIZE_MINIMIZED` / `SIZE_MAXIMIZED`.
fn size_type(style: u32) -> u64 {
    if style & WS_MINIMIZE != 0 {
        1
    } else if style & WS_MAXIMIZE != 0 {
        2
    } else {
        0
    }
}

pub(super) fn pack(low: i32, high: i32) -> u64 {
    // MAKELPARAM keeps the low 16 bits of each half, sign included.
    (u64::from(low as u16)) | (u64::from(high as u16) << 16)
}

/// The next guest `WINDOWPOS` buffer, or `None` when the guest heap is full.
pub(super) fn next_window_pos_slot(
    state: &mut WinApiState,
    engine: &mut dyn wie_cpu::CpuEngine,
) -> Option<u64> {
    let (mut base, index) = state.window_state().window_pos_ring;
    if base == 0 {
        base = state
            .heap_state
            .heap
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .alloc_coherent(engine, WINDOWPOS_SLOTS * WINDOWPOS_SLOT_SIZE);
        if base == 0 {
            return None;
        }
    }
    state.window_state().window_pos_ring = (base, (index + 1) % WINDOWPOS_SLOTS);
    Some(base + index * WINDOWPOS_SLOT_SIZE)
}

/// Send `WM_WINDOWPOSCHANGED` for a window whose record already holds the new
/// geometry. `None` when there is no guest `WndProc` to call.
///
/// Another thread's window cannot be called from here: its owner gets a
/// `WM_SIZE` in its queue, which [`host_resize`] turns back into this message.
pub(crate) fn pos_changed(
    state: &mut WinApiState,
    engine: &mut dyn wie_cpu::CpuEngine,
    window_handle: u64,
    flags: u32,
    outer_return: OuterReturn,
) -> Result<Option<GuestCallbackRequest>> {
    let Some(window) = find_window(state, window_handle) else {
        return Ok(None);
    };
    let (callback_address, unicode, owner_tid) =
        (window.window_proc, window.unicode, window.owner_tid);
    let (x, y, width, height) = (window.x, window.y, window.width, window.height);
    if callback_address == 0 {
        return Ok(None);
    }
    if owner_tid != 0 && owner_tid != state.kernel.threads.current_tid() {
        if flags & SWP_NOSIZE == 0 {
            state.post_message(
                crate::handles::Hwnd::from(window_handle),
                WinMsg::WM_SIZE.as_u32(),
                HOST_GEOMETRY_WPARAM,
                pack(width, height),
            )?;
        }
        return Ok(None);
    }
    let Some(window_pos_va) = next_window_pos_slot(state, engine) else {
        return Ok(None);
    };
    with_typed_write::<WinWindowPos, _, _>(engine, window_pos_va, |pos| {
        *pos = WinWindowPos {
            hwnd: window_handle,
            insert_after: 0,
            x,
            y,
            cx: width,
            cy: height,
            flags,
            _pad: 0,
        };
        Ok(())
    })
    .context("failed to write WINDOWPOS")?;
    let mut request = GuestCallbackRequest {
        callback_address,
        window_handle,
        message: WinMsg::WM_WINDOWPOSCHANGED.as_u32(),
        word_parameter: 0,
        long_parameter: window_pos_va,
        unicode,
        outer_return,
    };
    if flags & SWP_FRAMECHANGED != 0 {
        request = super::frame::ask_frame_first(state, engine, request, true)?;
    }
    Ok(Some(request))
}

/// `DefWindowProc(WM_WINDOWPOSCHANGED)`: `WM_SIZE` and `WM_MOVE`, as the flags
/// ask. One can be sent; when both are due the move is queued behind it.
pub(crate) fn default_pos_changed(
    state: &mut WinApiState,
    engine: &mut dyn wie_cpu::CpuEngine,
    window_handle: u64,
    window_pos_va: u64,
) -> Result<Option<WinApiControlSignal>> {
    if window_pos_va == 0 {
        return Ok(None);
    }
    let flags = with_typed_read::<WinWindowPos, _, _>(engine, window_pos_va, |pos| Ok(pos.flags))
        .context("failed to read WINDOWPOS")?;
    let Some(window) = find_window(state, window_handle) else {
        return Ok(None);
    };
    let (callback_address, unicode, style) = (window.window_proc, window.unicode, window.style);
    let size = pack(window.width, window.height);
    let origin = pack(window.x, window.y);
    let send = |message: WinMsg, word_parameter, long_parameter| {
        WinApiControlSignal::GuestCallbackRequested {
            request: GuestCallbackRequest {
                callback_address,
                window_handle,
                message: message.as_u32(),
                word_parameter,
                long_parameter,
                unicode,
                outer_return: OuterReturn::Fixed(0),
            },
        }
    };
    let moved = flags & SWP_NOMOVE == 0;
    if callback_address == 0 {
        return Ok(None);
    }
    if flags & SWP_NOSIZE != 0 {
        return Ok(moved.then(|| send(WinMsg::WM_MOVE, 0, origin)));
    }
    if moved {
        state.post_message(
            crate::handles::Hwnd::from(window_handle),
            WinMsg::WM_MOVE.as_u32(),
            0,
            origin,
        )?;
    }
    Ok(Some(send(WinMsg::WM_SIZE, size_type(style), size)))
}

/// Dispatch of a `WM_SIZE` the host queued: the native window has a new size.
///
/// The size is applied here as well as by the host, whose update is best effort
/// (it never waits for the state lock).
pub(crate) fn host_resize(
    state: &mut WinApiState,
    engine: &mut dyn wie_cpu::CpuEngine,
    window_handle: u64,
    long_parameter: u64,
) -> Result<Option<WinApiControlSignal>> {
    let width = i32::from(long_parameter as u16);
    let height = i32::from((long_parameter >> 16) as u16);
    if let Some(window) = find_window_mut(state, window_handle)
        && (window.width, window.height) != (width, height)
    {
        set_geometry(window, (window.x, window.y, width, height));
    }
    pos_changed(
        state,
        engine,
        window_handle,
        SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
        OuterReturn::Fixed(0),
    )
    .map(|request| request.map(Into::into))
}

/// Dispatch of a `WM_MOVE` the host queued: the user or the window manager put
/// the native window somewhere else.
pub(crate) fn host_move(
    state: &mut WinApiState,
    engine: &mut dyn wie_cpu::CpuEngine,
    window_handle: u64,
    long_parameter: u64,
) -> Result<Option<WinApiControlSignal>> {
    let x = i32::from(long_parameter as i16);
    let y = i32::from((long_parameter >> 16) as i16);
    let Some(window) = find_window_mut(state, window_handle) else {
        return Ok(None);
    };
    if (window.x, window.y) != (x, y) {
        (window.x, window.y) = (x, y);
        // A guest callback leaves without `finish`, whose mirror sync the
        // host's screen coordinates depend on.
        state.sync_window_mirror();
    }
    pos_changed(
        state,
        engine,
        window_handle,
        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        OuterReturn::Fixed(0),
    )
    .map(|request| request.map(Into::into))
}

/// `(x, y, width, height)` of a window at `rect` once it is maximized.
fn maximized_geometry(
    display: &crate::DisplayMetrics,
    rect: crate::monitors::Rect,
) -> (i32, i32, i32, i32) {
    let (left, top, right, bottom) = display.nearest_monitor(rect).1.work;
    (
        left,
        top,
        right.saturating_sub(left),
        bottom.saturating_sub(top),
    )
}

/// A captioned window whose creation style has `WS_MAXIMIZE` starts maximized:
/// the size its creator asked for is the one to restore to.
pub(super) fn start_maximized(state: &mut WinApiState, window_handle: u64) {
    use crate::user32::WS_CAPTION;
    let rect = super::screen_rect(state, window_handle).unwrap_or_default();
    let maximized = maximized_geometry(&state.display, rect);
    if let Some(window) = find_window_mut(state, window_handle).filter(|window| {
        window.parent_handle == crate::handles::Hwnd::NULL
            && window.style & WS_MAXIMIZE != 0
            && window.style & WS_CAPTION == WS_CAPTION
    }) {
        window.restore_rect = Some((window.x, window.y, window.width, window.height));
        set_geometry(window, maximized);
        state.window_state().touch_window_mirror();
    }
}

fn set_geometry(window: &mut crate::WindowRecord, rect: (i32, i32, i32, i32)) {
    (window.x, window.y, window.width, window.height) = rect;
    window.client_rect = (0, 0, window.width, window.height);
    window.invalidate();
    window.flags.insert(WindowFlags::ERASE_BACKGROUND);
}

/// Apply a `ShowWindow` command that changes the show state of a top-level
/// window, and tell the host. Returns whether anything changed; the caller owes
/// the guest a [`pos_changed`].
pub(crate) fn apply_show_state(state: &mut WinApiState, window_handle: u64, command: u64) -> bool {
    let rect = super::screen_rect(state, window_handle).unwrap_or_default();
    let maximized = maximized_geometry(&state.display, rect);
    let Some(window) = find_window_mut(state, window_handle)
        .filter(|window| window.parent_handle == crate::handles::Hwnd::NULL)
    else {
        return false;
    };
    let current = (window.x, window.y, window.width, window.height);
    let old_style = window.style;
    let (show, geometry) = match command {
        // SW_SHOWMINIMIZED, SW_MINIMIZE, SW_SHOWMINNOACTIVE, SW_FORCEMINIMIZE.
        2 | 6 | 7 | 11 => {
            window.style |= WS_MINIMIZE;
            (HostShow::Minimized, None)
        }
        // SW_MAXIMIZE.
        3 => {
            window.style = (old_style & !WS_MINIMIZE) | WS_MAXIMIZE;
            if old_style & WS_MAXIMIZE == 0 {
                window.restore_rect = Some(current);
                set_geometry(window, maximized);
            }
            (HostShow::Maximized, None)
        }
        // SW_SHOWNORMAL, SW_RESTORE. Restoring a minimized window brings back
        // the state it was minimized from.
        1 | 9 if old_style & WS_MINIMIZE != 0 && old_style & WS_MAXIMIZE != 0 => {
            window.style &= !WS_MINIMIZE;
            (HostShow::Maximized, None)
        }
        1 | 9 => {
            window.style &= !(WS_MINIMIZE | WS_MAXIMIZE);
            let rect = window.restore_rect.take();
            if let Some(rect) = rect {
                set_geometry(window, rect);
            }
            (HostShow::Restored, rect)
        }
        _ => return false,
    };
    if window.style == old_style {
        return false;
    }
    let window_state = state.window_state();
    if show == HostShow::Maximized {
        // The host places a window after it shows it, and an older move would
        // undo this.
        window_state
            .host_geometry_requests
            .retain(|(pending, _)| *pending != window_handle);
    }
    if let Some(rect) = geometry {
        window_state.request_host_geometry(window_handle, rect);
    }
    window_state.touch_window_mirror();
    state
        .present()
        .channel
        .push_show_request(crate::handles::Hwnd::from(window_handle), show);
    state.wake_presenter();
    true
}

/// The `ShowWindow` command of a `WM_SYSCOMMAND`, for `SC_MINIMIZE`,
/// `SC_MAXIMIZE` and `SC_RESTORE`. Windows keeps the low four bits for itself.
pub(crate) fn sys_command_show(word_parameter: u64) -> Option<u64> {
    match word_parameter & 0xFFF0 {
        0xF020 => Some(6),
        0xF030 => Some(3),
        0xF120 => Some(9),
        _ => None,
    }
}
