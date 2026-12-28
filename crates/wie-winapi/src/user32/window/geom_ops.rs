//! Geometry-changing window operations: `MoveWindow` (move/resize) and
//! `SetWindowPos` (move/resize/visibility/z-order), split from `geom.rs` / the
//! former `window.rs`.

use super::class::{find_window, find_window_mut};
use super::pos::{SWP_FRAMECHANGED, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, pos_changed};
use crate::OuterReturn;
use crate::capability::PresentAccess;
use crate::kernel32::low_u32;
use crate::state::WindowFlags;
use crate::user32::controls::layout_combo;
use crate::user32::{
    Context, FAKE_WINDOW_HANDLE, GuestCallbackRequest, HandlerContext, Result, WinApiControlSignal,
    WinApiHandlerResult, WinApiState, low_i32,
};
use crate::win64_args::{ArgReg, arg, read_arg};

/// Handles `USER32.dll!MoveWindow`.
pub fn handle_move_window(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let window_handle = read_arg(engine, ArgReg::Rcx, "MoveWindow")?;

    let x_raw = read_arg(engine, ArgReg::Rdx, "MoveWindow")?;

    let y_raw = read_arg(engine, ArgReg::R8, "MoveWindow")?;

    let width_raw = read_arg(engine, ArgReg::R9, "MoveWindow")?;

    let height_raw = arg(engine, 4).context("failed to read MoveWindow height")?;
    let repaint_raw = arg(engine, 5).context("failed to read MoveWindow repaint")?;

    let x = low_i32(x_raw, "MoveWindow x")?;
    let y = low_i32(y_raw, "MoveWindow y")?;
    let width = low_i32(width_raw, "MoveWindow width")?;
    let height = low_i32(height_raw, "MoveWindow height")?;

    // MoveWindow returns nonzero for the legacy fake window (which drives the
    // host winit window through the single-window WindowState fields) and for
    // any known window record; only an unknown handle fails (returns 0).
    // `forward_geometry` is whether a TOP-LEVEL window actually moved — the
    // host-forwarding gate below (children own no host window).
    let mut forward_geometry = false;
    // What `WM_WINDOWPOSCHANGED` reports as unchanged.
    let mut unchanged = SWP_NOMOVE | SWP_NOSIZE;

    let success = if window_handle == FAKE_WINDOW_HANDLE {
        let window = state.window_state();
        forward_geometry = (
            window.window_x,
            window.window_y,
            window.window_width,
            window.window_height,
        ) != (x, y, width, height);
        window.window_x = x;
        window.window_y = y;
        window.window_width = width;
        window.window_height = height;

        if repaint_raw != 0
            && let Some(window) = find_window_mut(state, window_handle)
        {
            // bRepaint = TRUE invalidates the window (real Windows generates
            // a WM_PAINT after the move) — the region stays dirty until the
            // next paint cycle repaints it.
            window.invalidate();
        }
        true
    } else if let Some(window) = find_window_mut(state, window_handle) {
        // Mirror the SetWindowPlacement geometry update (see
        // `handle_set_window_placement`): the outer rect lands on the record
        // and the client rect tracks the new size. MoveWindow carries no
        // visibility state, so `visible` stays untouched (the placement
        // branch derives it from showCmd).
        forward_geometry = window.parent_handle.as_u64() == 0
            && (window.x, window.y, window.width, window.height) != (x, y, width, height);
        unchanged = unchanged_flags(
            (window.x, window.y, window.width, window.height),
            (x, y, width, height),
        );
        window.x = x;
        window.y = y;
        window.width = width;
        window.height = height;
        window.client_rect = (0, 0, width, height);

        // MoveWindow(…, bRepaint = TRUE) invalidates the window — a WM_PAINT
        // is generated after the move (the moved window must repaint at its
        // new geometry); bRepaint = FALSE leaves the previous invalidation in
        // place. (The pre-fix semantics were inverted: TRUE *cleared* the
        // invalidation, so a resized control never repainted — e.g. the
        // multiline EDIT kept the status bar's stale pixels after the
        // View > Status Bar toggle until a click repainted it.)
        if repaint_raw != 0 {
            window.invalidate();
        }
        true
    } else {
        false
    };
    layout_combo(state, window_handle);

    // Host-forwarding: a moved/resized TOP-LEVEL window drives the winit
    // window, so record the new geometry and wake the presenter (the same
    // seam `SetWindowPlacement` / `SetWindowPos` use). Children composite into
    // their parent's surface and own no host window.
    if forward_geometry {
        let window_state = state.window_state();
        window_state.request_host_geometry(window_handle, (x, y, width, height));
        state.wake_presenter();
    }

    if unchanged != SWP_NOMOVE | SWP_NOSIZE
        && let Some(request) = pos_changed(
            state,
            engine,
            window_handle,
            unchanged,
            OuterReturn::Fixed(1),
        )?
    {
        state.sync_window_mirror();
        return Err(WinApiControlSignal::from(request).into());
    }

    let return_value = u64::from(success);

    ctx.finish(return_value)
}

/// The `SWP_NOMOVE` / `SWP_NOSIZE` bits of a change from `old` to `new`.
fn unchanged_flags(old: (i32, i32, i32, i32), new: (i32, i32, i32, i32)) -> u32 {
    let mut flags = 0;
    if (old.0, old.1) == (new.0, new.1) {
        flags |= SWP_NOMOVE;
    }
    if (old.2, old.3) == (new.2, new.3) {
        flags |= SWP_NOSIZE;
    }
    flags
}
/// Handles `USER32.dll!SetWindowPos`.
///
/// Applies the move/size/visibility part of the request to the window record
/// (or the legacy fake window's `WindowState` geometry fields) and tracks
/// the z-order (`hWndInsertAfter`): HWND_TOP / HWND_BOTTOM reorder the guest's
/// top-level list, which the host presenter mirrors into its NSWindows.
///
/// The `SWP_*` escapes are honored as on Windows: `SWP_NOSIZE` / `SWP_NOMOVE`
/// keep the current extent, `SWP_SHOWWINDOW` / `SWP_HIDEWINDOW` set the
/// visibility bit, `SWP_NOREDRAW` suppresses the invalidation that a
/// geometry or visibility change otherwise asks for, and `SWP_NOZORDER` skips
/// the stacking. A top-level window that actually moved forwards its new rect
/// to the host presenter (see `handle_set_window_placement`) so the winit
/// window follows without waiting for the next frame publish.
pub fn handle_set_window_pos(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let window_handle = read_arg(engine, ArgReg::Rcx, "SetWindowPos")?;
    let insert_after = read_arg(engine, ArgReg::Rdx, "SetWindowPos")?;
    let x_raw = read_arg(engine, ArgReg::R8, "SetWindowPos")?;
    let y_raw = read_arg(engine, ArgReg::R9, "SetWindowPos")?;

    // cx, cy and flags spill to the stack: the Win64 ABI's 5th..7th slots.
    let cx_raw = arg(engine, 4).context("failed to read SetWindowPos cx")?;
    let cy_raw = arg(engine, 5).context("failed to read SetWindowPos cy")?;
    let flags = low_u32(arg(engine, 6)?, "SetWindowPos flags")
        .context("failed to read SetWindowPos flags")?;

    let x = low_i32(x_raw, "SetWindowPos x")?;
    let y = low_i32(y_raw, "SetWindowPos y")?;
    let cx = low_i32(cx_raw, "SetWindowPos cx")?;
    let cy = low_i32(cy_raw, "SetWindowPos cy")?;

    set_window_pos(ctx, window_handle, insert_after, (x, y, cx, cy), flags, 1)
}

/// Handles `USER32.dll!DeferWindowPos`: `SetWindowPos` with the batch's handle in
/// front, which it returns. The windows move one by one, not at the end.
pub fn handle_defer_window_pos(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let batch = read_arg(engine, ArgReg::Rcx, "DeferWindowPos")?;
    let window_handle = read_arg(engine, ArgReg::Rdx, "DeferWindowPos")?;
    let insert_after = read_arg(engine, ArgReg::R8, "DeferWindowPos")?;
    let x = low_i32(read_arg(engine, ArgReg::R9, "DeferWindowPos")?, "x")?;
    let y = low_i32(arg(engine, 4)?, "DeferWindowPos y")?;
    let cx = low_i32(arg(engine, 5)?, "DeferWindowPos cx")?;
    let cy = low_i32(arg(engine, 6)?, "DeferWindowPos cy")?;
    let flags = low_u32(arg(engine, 7)?, "DeferWindowPos flags")?;
    set_window_pos(
        ctx,
        window_handle,
        insert_after,
        (x, y, cx, cy),
        flags,
        batch,
    )
}

/// Place a window, and answer `done` once the guest knows of it.
fn set_window_pos(
    ctx: &mut HandlerContext<'_>,
    window_handle: u64,
    insert_after: u64,
    (x, y, cx, cy): (i32, i32, i32, i32),
    flags: u32,
    done: u64,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let outer_return = OuterReturn::Fixed(done);
    let known = window_handle == FAKE_WINDOW_HANDLE || find_window(state, window_handle).is_some();
    if !known {
        let caller = state.process.process_id;
        let rect = (x, y, cx, cy);
        let asked = super::pos::place_foreign_window(window_handle, caller, rect, flags);
        return ctx.finish(if asked { done } else { 0 });
    }
    if let Some(request) = place_window(
        state,
        engine,
        window_handle,
        insert_after,
        (x, y, cx, cy),
        flags,
        outer_return,
    )? {
        return Err(WinApiControlSignal::from(request).into());
    }
    ctx.finish(done)
}

/// The `SetWindowPos` body, shared with `SetWindowPlacement`. The returned
/// callback tells the guest of the change and completes the calling API with
/// `outer_return`.
pub(super) fn place_window(
    state: &mut WinApiState,
    engine: &mut dyn wie_cpu::CpuEngine,
    window_handle: u64,
    insert_after: u64,
    (x, y, cx, cy): (i32, i32, i32, i32),
    flags: u32,
    outer_return: OuterReturn,
) -> Result<Option<GuestCallbackRequest>> {
    // The current geometry: SWP_NOSIZE / SWP_NOMOVE keep these components, and
    // the diff against them decides whether the window actually moved (the
    // host-forwarding and invalidation gate). An unknown handle has no entry
    // to update, and real Windows fails the call.
    let current = if window_handle == FAKE_WINDOW_HANDLE {
        let window = state.window_state();
        Some((
            window.window_x,
            window.window_y,
            window.window_width,
            window.window_height,
        ))
    } else {
        find_window(state, window_handle)
            .map(|window| (window.x, window.y, window.width, window.height))
    };

    let Some((old_x, old_y, old_width, old_height)) = current else {
        return Ok(None);
    };

    let new_x = if flags & SWP_NOMOVE == 0 { x } else { old_x };
    let new_y = if flags & SWP_NOMOVE == 0 { y } else { old_y };
    let new_width = if flags & SWP_NOSIZE == 0 {
        cx
    } else {
        old_width
    };
    let new_height = if flags & SWP_NOSIZE == 0 {
        cy
    } else {
        old_height
    };

    tracing::debug!(
        target: "wiegui",
        hwnd = window_handle,
        rect = ?(new_x, new_y, new_width, new_height),
        flags = format!("{flags:#x}"),
        "window placed"
    );
    let geometry_changed =
        (new_x, new_y, new_width, new_height) != (old_x, old_y, old_width, old_height);
    let resized = (new_width, new_height) != (old_width, old_height);

    // SWP_SHOWWINDOW / SWP_HIDEWINDOW are the only visibility inputs; without
    // either the record keeps its current state.
    let requested_visible = if flags & SWP_SHOWWINDOW != 0 {
        Some(true)
    } else if flags & SWP_HIDEWINDOW != 0 {
        Some(false)
    } else {
        None
    };

    // SWP_NOZORDER (0x0004): the caller explicitly leaves the z-order alone.
    if flags & SWP_NOZORDER == 0 {
        apply_z_order(state, window_handle, insert_after);
        state
            .window_state()
            .restack_child(window_handle, insert_after);
    }

    let mut top_level = window_handle == FAKE_WINDOW_HANDLE;
    let mut visible_changed = false;
    // The owner of a moved child: its vacated rect stays in the owner surface
    // until the owner repaints (see `handle_show_window`'s hide path).
    let mut owner_to_repaint = None;

    if window_handle == FAKE_WINDOW_HANDLE {
        let window = state.window_state();
        window.window_x = new_x;
        window.window_y = new_y;
        window.window_width = new_width;
        window.window_height = new_height;
        if let Some(visible) = requested_visible {
            visible_changed = window.window_visible != visible;
            window.window_visible = visible;
        }
    } else if let Some(window) = find_window_mut(state, window_handle) {
        top_level = window.parent_handle.as_u64() == 0;
        window.x = new_x;
        window.y = new_y;
        window.width = new_width;
        window.height = new_height;
        if flags & SWP_NOSIZE == 0 {
            // The outer rect is what SetWindowPos sets; the client rect keeps
            // its window-relative origin and tracks the new size.
            window.client_rect = (0, 0, new_width, new_height);
        }
        if let Some(visible) = requested_visible {
            visible_changed = window.visible != visible;
            window.visible = visible;
        }
        if flags & SWP_NOREDRAW == 0 && (geometry_changed || visible_changed) {
            window.invalidate();
            // Showing or resizing refills the client with the class-brush
            // background before the guest paints (mirrors ShowWindow and
            // SetWindowPlacement); a plain move only needs the repaint.
            if resized || (visible_changed && window.visible) {
                window.flags.insert(WindowFlags::ERASE_BACKGROUND);
            }
        }
        if geometry_changed && !top_level {
            owner_to_repaint = Some(window.parent_handle.as_u64());
        }
    }

    if resized {
        layout_combo(state, window_handle);
    }

    if flags & SWP_NOREDRAW == 0 && (geometry_changed || visible_changed) {
        if let Some(owner) = owner_to_repaint
            && let Some(window) = find_window_mut(state, owner)
        {
            window.invalidate();
            window.flags.insert(WindowFlags::ERASE_BACKGROUND);
        }
        // Bumps the TOP-LEVEL content revision of whichever window this is: a
        // child resolves to its ancestor, the surface that composites it.
        if visible_changed && requested_visible == Some(true) {
            // What is inside was not drawn while this window was hidden.
            crate::user32::dialog::invalidate_subtree(state, window_handle.into());
        }
        crate::present::PresentState::request_paint(state, window_handle);
    }

    if top_level && geometry_changed {
        let window_state = state.window_state();
        window_state.request_host_geometry(window_handle, (new_x, new_y, new_width, new_height));
        state.wake_presenter();
    }

    if geometry_changed || visible_changed || flags & SWP_FRAMECHANGED != 0 {
        let unchanged = unchanged_flags(
            (old_x, old_y, old_width, old_height),
            (new_x, new_y, new_width, new_height),
        );
        let changed = (flags & !(SWP_NOMOVE | SWP_NOSIZE)) | unchanged;
        // The callback leaves without `finish`, whose mirror sync the host
        // hit-test depends on.
        state.sync_window_mirror();
        return pos_changed(state, engine, window_handle, changed, outer_return);
    }
    Ok(None)
}

/// Map `hWndInsertAfter` onto a presenter z-order move.
///
/// Takes the presenter capability rather than the state: reordering the
/// top-level list is the only effect the z-order mapping may have, and the
/// signature is what holds it to that (ADR-0005 stage 2).
fn apply_z_order(state: &mut dyn PresentAccess, window_handle: u64, insert_after: u64) {
    let hwnd = crate::handles::Hwnd::from(window_handle);
    // hWndInsertAfter read as its SIGNED sentinel values: HWND_TOP = 0,
    // HWND_BOTTOM = 1, HWND_TOPMOST = -1, HWND_NOTOPMOST = -2. Any other
    // value is a window handle (place the window below that window) —
    // not tracked here, keeping the minimal z-order model.
    match insert_after {
        0 | HWND_TOPMOST => {
            state.z_order_to_top(hwnd);
        }
        1 => {
            state.z_order_to_bottom(hwnd);
        }
        // Among them HWND_NOTOPMOST (-2), which leaves an ordinary window
        // where it is; whether a window was topmost is not tracked.
        _ => {}
    }
}

/// `SetWindowPos` flag bit: do not invalidate the window for a repaint.
pub(super) const SWP_NOREDRAW: u32 = 0x0008;

/// `SetWindowPos` flag bit: show the window.
const SWP_SHOWWINDOW: u32 = 0x0040;

/// `SetWindowPos` flag bit: hide the window.
const SWP_HIDEWINDOW: u32 = 0x0080;

/// `hWndInsertAfter` sentinel: place the window above all non-topmost
/// windows (`(HWND)-1` as u64).
const HWND_TOPMOST: u64 = 0xFFFF_FFFF_FFFF_FFFF;
