//! USER32 enumeration + caret lane (soft-dispatch): `EnumWindows`,
//! `EnumChildWindows`, `FindWindowA/W`, the caret family (`CreateCaret`,
//! `SetCaretPos`, `GetCaretPos`, `ShowCaret`, `HideCaret`, `DestroyCaret`)
//! and the `DrawIcon*` no-ops.
//!
//! Routed from `dispatch_user32_extra` (user32/mod.rs) — the string-match
//! fallback the dense `WinApiId` table does not cover. All handlers here are
//! the "universal but partial" Tier-2 surface; none are hot-path APIs.

use crate::win64_args::{ArgReg, read_arg};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use super::{
    Context, GuestCallbackRequest, HandlerContext, Result, WinApiControlSignal,
    WinApiHandlerResult, WindowClassIdentifier, is_known_window, low_i32, read_guest_ansi_lossy,
    read_guest_utf16_lossy, read_window_class_identifier_a, read_window_class_identifier_w,
    with_typed_write,
};
use crate::guest_layout::WinPoint;
use crate::handles::Hwnd;
use crate::present::peer_windows;
use crate::{OuterReturn, WinApiState};

/// Per-window caret size stored by `CreateCaret(hWnd, hBitmap, nWidth,
/// nHeight)`.
///
/// Real Windows owns one caret per thread (a thread-relative object), but the
/// API keys the width/height on the window; keeping the sizes keyed by hwnd
/// mirrors the API shape without touching `WindowRecord` (the record carries
/// no caret field, so the static-store approach is used — the `strtok` SAVE
/// pattern, process-global like the real single caret). `HashMap::new` is not
/// `const`, so the store is a small pair `Vec` (the `PICK_MOUNTS` shape). A
/// poisoned lock fail-closes: the handler reports the call as failed instead
/// of unwinding.
static CARET_SIZES: Mutex<Vec<(u64, (u64, u64))>> = Mutex::new(Vec::new());

/// The thread-global caret position stored by `SetCaretPos`, read back by
/// `GetCaretPos`. `None` = never set (GetCaretPos then returns (0, 0)).
static CARET_POSITION: Mutex<Option<(i32, i32)>> = Mutex::new(None);

/// Dispatches the enum/caret/drawicon lane of `dispatch_user32_extra`.
pub(crate) fn soft_handler(name: &str) -> Option<crate::soft_dispatch::SoftHandler> {
    let handler: crate::soft_dispatch::SoftHandler = match name.to_ascii_lowercase().as_str() {
        "enumwindows" => handle_enum_windows,

        "enumchildwindows" => handle_enum_child_windows,

        "findwindowa" => handle_find_window_a,

        "findwindoww" => handle_find_window_w,

        "findwindowexw" => handle_find_window_ex_w,

        "createcaret" => handle_create_caret,

        "setcaretpos" => handle_set_caret_pos,

        "getcaretpos" => handle_get_caret_pos,

        "showcaret" => handle_show_caret,

        "hidecaret" => handle_hide_caret,

        "destroycaret" => handle_destroy_caret,

        // mingw's user32 import lib exports the plain name "DrawIcon" (not
        // DrawIconA/DrawIconW) — cover both spellings.
        "drawicon" | "drawicona" | "drawiconw" => handle_draw_icon,

        "drawiconex" => handle_draw_icon_ex,

        _ => return None,
    };
    Some(handler)
}

/// Window enumerations whose callback is running or has more windows to see.
struct WindowEnumeration {
    id: u64,
    windows: std::vec::IntoIter<u64>,
    callback: u64,
    long_parameter: u64,
}

static ENUMERATIONS: Mutex<Vec<WindowEnumeration>> = Mutex::new(Vec::new());
/// Far from the ids of the font and DirectInput enumerations, and without the bit
/// of the display walks: the runtime continues them all through one entry point.
static NEXT_ENUMERATION: AtomicU64 = AtomicU64::new(1 << 62);

fn enumerations() -> MutexGuard<'static, Vec<WindowEnumeration>> {
    ENUMERATIONS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `WNDENUMPROC(hwnd, lParam)` for one window.
fn enumeration_request(callback: u64, window: u64, long_parameter: u64) -> GuestCallbackRequest {
    GuestCallbackRequest {
        callback_address: callback,
        window_handle: window,
        // The enumeration bridge puts this one in RDX.
        word_parameter: long_parameter,
        message: 0,
        long_parameter: 0,
        unicode: false,
        outer_return: OuterReturn::Passthrough,
    }
}

/// Call the guest's `WNDENUMPROC` for each window until it returns FALSE; the
/// API returns what the last call did.
fn enumerate_windows(
    ctx: &mut HandlerContext<'_>,
    windows: Vec<u64>,
    callback: u64,
    long_parameter: u64,
) -> Result<WinApiHandlerResult> {
    if callback == 0 {
        return ctx.finish(0);
    }
    let mut windows = windows.into_iter();
    let Some(first) = windows.next() else {
        return ctx.finish(1);
    };
    let enumeration_id = NEXT_ENUMERATION.fetch_add(1, Ordering::Relaxed);
    enumerations().push(WindowEnumeration {
        id: enumeration_id,
        windows,
        callback,
        long_parameter,
    });
    Err(WinApiControlSignal::EnumerationCallbackRequested {
        request: enumeration_request(callback, first, long_parameter),
        enumeration_id,
    }
    .into())
}

/// The call for the next window of an enumeration whose callback returned
/// `wanted`. The outer `None`: `enumeration_id` is not one of these.
pub(crate) fn continue_window_enumeration(
    state: &mut WinApiState,
    enumeration_id: u64,
    wanted: bool,
) -> Option<Option<GuestCallbackRequest>> {
    let caller = state.process.process_id;
    let mut running = enumerations();
    let index = running.iter().position(|it| it.id == enumeration_id)?;
    let entry = running.get_mut(index)?;
    // The callback may have destroyed some of the windows still to come.
    let next = entry.windows.find(|&window| {
        wanted
            && (is_known_window(state, window)
                || peer_windows::foreign_owner(window, caller).is_some())
    });
    let request =
        next.map(|window| enumeration_request(entry.callback, window, entry.long_parameter));
    if request.is_none() {
        drop(running.swap_remove(index));
    }
    Some(request)
}

/// The windows with this parent, in creation order: Windows enumerates in
/// Z-order.
fn children_of(state: &mut WinApiState, parent_handle: u64) -> Vec<u64> {
    let windows = &state.window_state().windows;
    windows
        .iter()
        .filter(|window| window.parent_handle == Hwnd::from(parent_handle))
        .map(|window| window.handle.as_u64())
        .collect()
}

/// The top-level windows of every guest process, the caller's first.
fn top_level_windows(state: &mut WinApiState) -> Vec<u64> {
    let mut windows = children_of(state, 0);
    windows.extend(peer_windows::foreign_top_levels(state.process.process_id));
    windows
}

/// Handles `USER32.dll!EnumWindows`.
pub(crate) fn handle_enum_windows(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let callback = read_arg(ctx.engine, ArgReg::Rcx, "EnumWindows")?;
    let long_parameter = read_arg(ctx.engine, ArgReg::Rdx, "EnumWindows")?;
    let windows = top_level_windows(ctx.state);
    enumerate_windows(ctx, windows, callback, long_parameter)
}

/// Handles `USER32.dll!EnumChildWindows`: every descendant, each one before its
/// own children. A NULL parent is equivalent to `EnumWindows`.
pub(crate) fn handle_enum_child_windows(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let parent_handle = read_arg(ctx.engine, ArgReg::Rcx, "EnumChildWindows")?;
    let callback = read_arg(ctx.engine, ArgReg::Rdx, "EnumChildWindows")?;
    let long_parameter = read_arg(ctx.engine, ArgReg::R8, "EnumChildWindows")?;
    let windows = if parent_handle == 0 {
        top_level_windows(ctx.state)
    } else {
        descendants_of(ctx.state, parent_handle)
    };
    enumerate_windows(ctx, windows, callback, long_parameter)
}

fn descendants_of(state: &mut WinApiState, parent_handle: u64) -> Vec<u64> {
    let mut pending = children_of(state, parent_handle);
    pending.reverse();
    let mut found = Vec::new();
    while let Some(window) = pending.pop() {
        // A guest can make a parent loop with `SetParent`.
        if window == parent_handle || found.contains(&window) {
            continue;
        }
        found.push(window);
        pending.extend(children_of(state, window).into_iter().rev());
    }
    found
}

/// Handles `USER32.dll!FindWindowA`.
pub(crate) fn handle_find_window_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let class_name_va = read_arg(engine, ArgReg::Rcx, "FindWindowA")?;
    let window_name_va = read_arg(engine, ArgReg::Rdx, "FindWindowA")?;
    let class_identifier = read_window_class_identifier_a(engine, class_name_va)?;
    let window_name = read_guest_ansi_lossy(engine, window_name_va, 256)
        .context("failed to read FindWindowA window name")?;
    let hwnd = find_window_by_class_and_title(ctx.state, &class_identifier, &window_name);
    ctx.finish(hwnd)
}

/// Handles `USER32.dll!FindWindowW`.
pub(crate) fn handle_find_window_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let class_name_va = read_arg(engine, ArgReg::Rcx, "FindWindowW")?;
    let window_name_va = read_arg(engine, ArgReg::Rdx, "FindWindowW")?;
    let class_identifier = read_window_class_identifier_w(engine, class_name_va)?;
    let window_name = read_guest_utf16_lossy(engine, window_name_va, 256)
        .context("failed to read FindWindowW window name")?;
    let hwnd = find_window_by_class_and_title(ctx.state, &class_identifier, &window_name);
    ctx.finish(hwnd)
}

/// The first top-level window whose class identifier and (optional) title
/// both match — `FindWindow`'s contract. Both matchers are case-insensitive
/// (MSDN), and an empty name (NULL argument) matches any title.
fn find_window_by_class_and_title(
    state: &mut WinApiState,
    class_identifier: &WindowClassIdentifier,
    window_name: &str,
) -> u64 {
    state
        .window_state()
        .windows
        .iter()
        .find(|window| {
            window.parent_handle == Hwnd::NULL
                && window_class_matches(window, class_identifier)
                && (window_name.is_empty() || window.title.eq_ignore_ascii_case(window_name))
        })
        .map_or(0, |window| window.handle.as_u64())
}

fn window_class_matches(window: &super::WindowRecord, identifier: &WindowClassIdentifier) -> bool {
    match identifier {
        WindowClassIdentifier::Atom(atom) => window.class_atom == *atom,
        WindowClassIdentifier::Name(name) => window.class_name.eq_ignore_ascii_case(name),
    }
}

/// Handles `USER32.dll!FindWindowExW` — the first child of `hwndParent` after
/// `hwndChildAfter` whose class and title match.
///
/// Win64 ABI: `rcx` = `hwndParent`, `rdx` = `hwndChildAfter`, `r8` =
/// `lpszClass`, `r9` = `lpszWindow`. A NULL class or title matches any, and a
/// non-NULL `hwndChildAfter` starts the search at the NEXT window in creation
/// order — the "walk the children" contract a caller uses to enumerate. A
/// NULL `hwndParent` searches top-level windows (`parent_handle == NULL`), as
/// on Windows.
pub(crate) fn handle_find_window_ex_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let parent_handle = read_arg(engine, ArgReg::Rcx, "FindWindowExW")?;
    let child_after = read_arg(engine, ArgReg::Rdx, "FindWindowExW")?;
    let class_name_va = read_arg(engine, ArgReg::R8, "FindWindowExW")?;
    let window_name_va = read_arg(engine, ArgReg::R9, "FindWindowExW")?;

    // NULL is "any", which is why the identifier stays optional: an empty
    // class name would otherwise match only a window whose class is unnamed.
    let class_identifier = if class_name_va == 0 {
        None
    } else {
        Some(read_window_class_identifier_w(engine, class_name_va)?)
    };
    let window_name = read_guest_utf16_lossy(engine, window_name_va, 256)
        .context("failed to read FindWindowExW window name")?;

    let parent = Hwnd::from(parent_handle);
    let mut skip_until = (child_after != 0).then(|| Hwnd::from(child_after));
    let mut found = 0;
    for window in &state.window_state().windows {
        if let Some(previous) = skip_until {
            if window.handle == previous {
                skip_until = None;
            }
            continue;
        }
        let class_matches = class_identifier
            .as_ref()
            .is_none_or(|identifier| window_class_matches(window, identifier));
        if window.parent_handle == parent
            && class_matches
            && (window_name.is_empty() || window.title.eq_ignore_ascii_case(&window_name))
        {
            found = window.handle.as_u64();
            break;
        }
    }
    ctx.finish(found)
}

/// Handles `USER32.dll!CreateCaret`.
///
/// Win64 ABI: `rcx` = `hWnd`, `rdx` = `hBitmap`, `r8` = `nWidth`, `r9` =
/// `nHeight`. Stores the requested width/height for the window; the caret is
/// never rendered (KISS — the EDIT control paints its own caret).
pub(crate) fn handle_create_caret(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let window_handle = read_arg(engine, ArgReg::Rcx, "CreateCaret")?;
    let _bitmap_handle = read_arg(engine, ArgReg::Rdx, "CreateCaret")?;
    let width = read_arg(engine, ArgReg::R8, "CreateCaret")?;
    let height = read_arg(engine, ArgReg::R9, "CreateCaret")?;

    if !is_known_window(state, window_handle) {
        return ctx.finish(0);
    }

    let mut sizes = CARET_SIZES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(entry) = sizes.iter_mut().find(|(hwnd, _)| *hwnd == window_handle) {
        entry.1 = (width, height);
    } else {
        sizes.push((window_handle, (width, height)));
    }

    drop(sizes);
    state.window_state().ime.caret = Some(crate::imm32::TextCaret {
        window: crate::handles::Hwnd::from(window_handle),
        x: 0,
        y: 0,
        height: i32::try_from(height & 0xFFFF).unwrap_or(0),
    });

    ctx.finish(1)
}

/// Handles `USER32.dll!SetCaretPos`.
///
/// Win64 ABI: `rcx` = `X`, `rdx` = `Y` (sign-extended `int`s).
pub(crate) fn handle_set_caret_pos(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let x_raw = read_arg(engine, ArgReg::Rcx, "SetCaretPos")?;
    let y_raw = read_arg(engine, ArgReg::Rdx, "SetCaretPos")?;
    let x = low_i32(x_raw, "SetCaretPos x")?;
    let y = low_i32(y_raw, "SetCaretPos y")?;

    *CARET_POSITION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((x, y));
    if let Some(caret) = &mut ctx.state.window_state().ime.caret {
        (caret.x, caret.y) = (x, y);
    }

    ctx.finish(1)
}

/// Handles `USER32.dll!GetCaretPos`.
///
/// Win64 ABI: `rcx` = `lpPoint`. Writes the stored caret position (0, 0 when
/// never set) as a `POINT` and returns TRUE.
pub(crate) fn handle_get_caret_pos(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let point_va = read_arg(engine, ArgReg::Rcx, "GetCaretPos")?;

    let (x, y) = CARET_POSITION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .unwrap_or((0, 0));

    if point_va != 0 {
        with_typed_write::<WinPoint, _, _>(engine, point_va, |point| {
            point.x = x;
            point.y = y;
            Ok(())
        })
        .context("failed to write GetCaretPos POINT")?;
    }

    ctx.finish(1)
}

/// Handles `USER32.dll!ShowCaret`.
pub(crate) fn handle_show_caret(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _window_handle = read_arg(ctx.engine, ArgReg::Rcx, "ShowCaret")?;
    ctx.finish(1)
}

/// Handles `USER32.dll!HideCaret`.
pub(crate) fn handle_hide_caret(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _window_handle = read_arg(ctx.engine, ArgReg::Rcx, "HideCaret")?;
    ctx.finish(1)
}

/// Handles `USER32.dll!DestroyCaret`.
///
/// Real `DestroyCaret` takes no argument; the micro passes the caret's hwnd
/// in RCX anyway, so the stored size keyed by that handle (if any) is
/// dropped. The position is not cleared (Windows keeps it thread-global).
pub(crate) fn handle_destroy_caret(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let window_handle = read_arg(ctx.engine, ArgReg::Rcx, "DestroyCaret")?;

    let mut sizes = CARET_SIZES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    sizes.retain(|(hwnd, _)| *hwnd != window_handle);
    ctx.state.window_state().ime.caret = None;

    ctx.finish(1)
}

/// Handles `USER32.dll!DrawIconA` and `DrawIconW`.
///
/// Win64 ABI: `rcx` = `hDC`, `rdx` = `X`, `r8` = `Y`, `r9` = `hIcon`. Icons
/// are decorative (nothing is rendered) — the call always succeeds.
pub(crate) fn handle_draw_icon(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _dc = read_arg(ctx.engine, ArgReg::Rcx, "DrawIcon")?;
    let _x = read_arg(ctx.engine, ArgReg::Rdx, "DrawIcon")?;
    let _y = read_arg(ctx.engine, ArgReg::R8, "DrawIcon")?;
    let _icon = read_arg(ctx.engine, ArgReg::R9, "DrawIcon")?;
    ctx.finish(1)
}

/// Handles `USER32.dll!DrawIconEx` — no-op like the plain `DrawIcon` (nine
/// arguments, none of them consumed).
pub(crate) fn handle_draw_icon_ex(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let _dc = read_arg(ctx.engine, ArgReg::Rcx, "DrawIconEx")?;
    let _x = read_arg(ctx.engine, ArgReg::Rdx, "DrawIconEx")?;
    let _y = read_arg(ctx.engine, ArgReg::R8, "DrawIconEx")?;
    let _icon = read_arg(ctx.engine, ArgReg::R9, "DrawIconEx")?;
    ctx.finish(1)
}
