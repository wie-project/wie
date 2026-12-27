//! Who draws a window's title bar, and what a click on a guest-drawn one does.
//!
//! `GWL_STYLE` does not say it: Chromium keeps `WS_CAPTION` (for snapping and
//! the system menu) and answers `WM_NCCALCSIZE` with a client area that covers
//! the caption. So WIE sends that message and looks at the answer. Such a window
//! gets no host title bar, which leaves the guest's own as the only one that can
//! move the window: `WM_NCHITTEST` tells where it is.

use super::class::{find_window, find_window_mut};
use super::geom::window_screen_origin;
use super::pos::{next_window_pos_slot, pack};
use crate::OuterReturn;
use crate::capability::PresentAccess;
use crate::guest_layout::{WinNcCalcSizeParams, WinRect};
use crate::handles::Hwnd;
use crate::present::HostShow;
use crate::state::WindowFlags;
use crate::user32::wm::WinMsg;
use crate::user32::{
    Context, FrameStyle, GuestCallbackRequest, Result, WinApiState, with_typed_read,
    with_typed_write,
};

/// Height of the caption `DefWindowProc` reserves (Windows at 96 DPI). Used only
/// to compare against the guest's answer: a WIE client area is the whole window.
const CAPTION_INSET: i32 = 31;

/// `WM_NCHITTEST` results (winuser.h).
pub(crate) const HTCLIENT: u64 = 1;
pub(crate) const HTCAPTION: u64 = 2;

/// A `WM_NCCALCSIZE` in flight, and the message its API owes the guest next.
#[derive(Debug)]
pub(crate) struct FrameQuery {
    rect_va: u64,
    next: GuestCallbackRequest,
}

/// `next`, preceded by a `WM_NCCALCSIZE` when the window has a caption the guest
/// may want for itself. `all_params` is the message's `wParam`: a creation
/// passes a bare `RECT`, a frame change the whole `NCCALCSIZE_PARAMS`.
pub(super) fn ask_frame_first(
    state: &mut WinApiState,
    engine: &mut dyn wie_cpu::CpuEngine,
    next: GuestCallbackRequest,
    all_params: bool,
) -> Result<GuestCallbackRequest> {
    let Some(rect) = find_window(state, next.window_handle)
        .filter(|window| {
            window.parent_handle == Hwnd::NULL
                && FrameStyle::from_guest_style(window.style).decorated
        })
        .map(|window| WinRect {
            left: window.x,
            top: window.y,
            right: window.x.saturating_add(window.width),
            bottom: window.y.saturating_add(window.height),
        })
    else {
        return Ok(next);
    };
    let Some(rect_va) = next_window_pos_slot(state, engine) else {
        return Ok(next);
    };
    with_typed_write::<WinNcCalcSizeParams, _, _>(engine, rect_va, |params| {
        *params = WinNcCalcSizeParams {
            rects: [rect; 3],
            window_pos_va: if all_params { next.long_parameter } else { 0 },
        };
        Ok(())
    })
    .context("failed to write NCCALCSIZE_PARAMS")?;
    let queries = &mut state.window_state().frame_queries;
    // An older entry on this buffer belongs to a callback the guest unwound.
    queries.retain(|query| query.rect_va != rect_va);
    queries.push(FrameQuery { rect_va, next });
    Ok(GuestCallbackRequest {
        message: WinMsg::WM_NCCALCSIZE.as_u32(),
        word_parameter: u64::from(all_params),
        long_parameter: rect_va,
        outer_return: OuterReturn::FrameQuery(rect_va),
        ..next
    })
}

/// The guest answered the `WM_NCCALCSIZE` on `rect_va`: record who draws the
/// caption and hand back the message that was waiting for it.
pub(super) fn frame_answered(
    state: &mut WinApiState,
    engine: &mut dyn wie_cpu::CpuEngine,
    rect_va: u64,
) -> Result<Option<GuestCallbackRequest>> {
    let queries = &mut state.window_state().frame_queries;
    let Some(index) = queries.iter().position(|query| query.rect_va == rect_va) else {
        return Ok(None);
    };
    let next = queries.swap_remove(index).next;
    let client_top = with_typed_read::<WinRect, _, _>(engine, rect_va, |rect| Ok(rect.top))
        .context("failed to read the WM_NCCALCSIZE answer")?;
    if let Some(window) = find_window_mut(state, next.window_handle) {
        let guest_frame = client_top.saturating_sub(window.y) < CAPTION_INSET;
        if guest_frame != window.flags.contains(WindowFlags::GUEST_FRAME) {
            if guest_frame {
                window.flags.insert(WindowFlags::GUEST_FRAME);
            } else {
                window.flags.remove(WindowFlags::GUEST_FRAME);
            }
            state.window_state().touch_window_mirror();
            state.sync_window_mirror();
            state.wake_presenter();
        }
    }
    Ok(Some(next))
}

/// `DefWindowProc(WM_NCCALCSIZE)`: the system draws the caption, so the client
/// area starts below it.
pub(crate) fn default_calc_size(
    state: &mut WinApiState,
    engine: &mut dyn wie_cpu::CpuEngine,
    window_handle: u64,
    rect_va: u64,
) -> Result<()> {
    let captioned = find_window(state, window_handle).is_some_and(|window| {
        window.parent_handle == Hwnd::NULL && FrameStyle::from_guest_style(window.style).decorated
    });
    if captioned && rect_va != 0 {
        let mut client = with_typed_read::<WinRect, _, _>(engine, rect_va, |rect| Ok(*rect))
            .context("failed to read the proposed client area")?;
        client.top = client.top.saturating_add(CAPTION_INSET);
        with_typed_write::<WinRect, _, _>(engine, rect_va, |rect| {
            *rect = client;
            Ok(())
        })
        .context("failed to write the default client area")?;
    }
    Ok(())
}

/// The top-level window `window_handle` lives in.
fn root_of(state: &mut WinApiState, window_handle: u64) -> Hwnd {
    let mut root = Hwnd::from(window_handle);
    // Bounded walk: a corrupted parent cycle must not hang the host.
    for _ in 0..64 {
        match find_window(state, root.as_u64()).map(|window| window.parent_handle) {
            Some(parent) if parent != Hwnd::NULL => root = parent,
            _ => break,
        }
    }
    root
}

/// The client point of a mouse message as a screen `lParam`.
fn to_screen(state: &mut WinApiState, message: &GuestCallbackRequest) -> Option<u64> {
    let (left, top) = window_screen_origin(state, message.window_handle)?;
    Some(pack(
        left.saturating_add(i32::from(message.long_parameter as i16)),
        top.saturating_add(i32::from((message.long_parameter >> 16) as i16)),
    ))
}

/// The `WM_NCHITTEST` a left press owes the guest before it is delivered, when
/// the press lands in a window whose caption the guest draws.
///
/// Windows asks for every mouse message. WIE asks only where the answer changes
/// something: a press that turns out to be on the caption.
pub(crate) fn hit_test_press(
    state: &mut WinApiState,
    press: GuestCallbackRequest,
) -> Option<GuestCallbackRequest> {
    if press.message != WinMsg::WM_LBUTTONDOWN.as_u32()
        && press.message != WinMsg::WM_LBUTTONDBLCLK.as_u32()
    {
        return None;
    }
    let root = root_of(state, press.window_handle);
    if !find_window(state, root.as_u64())?
        .flags
        .contains(WindowFlags::GUEST_FRAME)
    {
        return None;
    }
    let screen = to_screen(state, &press)?;
    Some(GuestCallbackRequest {
        message: WinMsg::WM_NCHITTEST.as_u32(),
        word_parameter: 0,
        long_parameter: screen,
        outer_return: OuterReturn::HitTest {
            double: press.message == WinMsg::WM_LBUTTONDBLCLK.as_u32(),
            callback_address: press.callback_address,
            window_handle: press.window_handle,
            word_parameter: press.word_parameter,
            long_parameter: press.long_parameter,
            screen,
            unicode: press.unicode,
        },
        ..press
    })
}

/// The press a finished [`hit_test_press`] was holding back: a non-client one on
/// the caption, the original anywhere else.
pub(super) fn press_after_hit_test(
    state: &mut WinApiState,
    outer_return: OuterReturn,
    hit: u64,
) -> Option<GuestCallbackRequest> {
    let OuterReturn::HitTest {
        double,
        callback_address,
        window_handle,
        word_parameter,
        long_parameter,
        screen,
        unicode,
    } = outer_return
    else {
        return None;
    };
    tracing::debug!(target: "wiegui", hwnd = window_handle, hit, "WM_NCHITTEST for a press");
    if hit == HTCAPTION && !double {
        // Windows leaves this to DefWindowProc, but Chromium keeps the press to
        // itself and still expects to be moved. The host drags only once the
        // pointer moves with the button held, so a plain click does nothing.
        begin_move(state, window_handle);
    }
    let (message, word_parameter, long_parameter) = match (hit == HTCAPTION, double) {
        (true, false) => (WinMsg::WM_NCLBUTTONDOWN, HTCAPTION, screen),
        (true, true) => (WinMsg::WM_NCLBUTTONDBLCLK, HTCAPTION, screen),
        (false, false) => (WinMsg::WM_LBUTTONDOWN, word_parameter, long_parameter),
        (false, true) => (WinMsg::WM_LBUTTONDBLCLK, word_parameter, long_parameter),
    };
    Some(GuestCallbackRequest {
        callback_address,
        window_handle,
        message: message.as_u32(),
        word_parameter,
        long_parameter,
        unicode,
        outer_return: OuterReturn::Passthrough,
    })
}

/// Let the user move the window until the button is released: what
/// `DefWindowProc` does for a press on the caption and for `SC_MOVE` by mouse.
pub(crate) fn begin_move(state: &mut WinApiState, window_handle: u64) {
    let root = root_of(state, window_handle);
    state
        .present()
        .channel
        .push_show_request(root, HostShow::Moving);
    state.wake_presenter();
}

/// The `ShowWindow` command a double click on the caption stands for, with the
/// window it applies to.
pub(crate) fn caption_double_click(
    state: &mut WinApiState,
    window_handle: u64,
) -> Option<(u64, u64)> {
    const WS_MAXIMIZEBOX: u32 = 0x0001_0000;
    const SW_MAXIMIZE: u64 = 3;
    const SW_RESTORE: u64 = 9;
    let root = root_of(state, window_handle).as_u64();
    let style = find_window(state, root)?.style;
    (style & WS_MAXIMIZEBOX != 0).then_some((
        root,
        if style & super::pos::WS_MAXIMIZE != 0 {
            SW_RESTORE
        } else {
            SW_MAXIMIZE
        },
    ))
}
