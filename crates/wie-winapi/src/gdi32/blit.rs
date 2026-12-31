use crate::win64_args::arg;
use anyhow::{Context, Result};

use crate::capability::PresentAccess;
use crate::gdi32::canvas::{self, Source};
use crate::guest_layout::Rect;
use crate::guest_memory::with_typed_read;
use crate::user32::WS_CLIPCHILDREN;
use crate::win64_args::{ArgReg, read_arg};
use crate::{
    HandlerContext, WinApiHandlerResult, WinApiState, WindowRecord, gdi32::DcKind,
    gdi32::pixel::clip_blit_rect, gdi32::state::brush_color, user32::low_i32,
};
use wie_cpu::mask_bgra_to_0rgb;

const WS_CLIPSIBLINGS: u32 = 0x0400_0000;

/// ROP codes.
pub(super) const SRCCOPY: u32 = 0x00CC_0020;
const BLACKNESS: u32 = 0x0000_0042;
const PATCOPY: u32 = 0x00F0_0021;
const WHITENESS: u32 = 0x00FF_0062;

/// Axis-aligned integer rect with an exclusive right/bottom edge.
///
/// Also carried by [`crate::present::SurfaceFrame::region`] and
/// [`crate::present::WindowSurface::dirty`] as the B3 partial-repaint region.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl IRect {
    /// Degenerate (empty) rect — "nothing dirty" in a [`crate::present`]
    /// dirty accumulator (the inverse of `None`, which means "full surface").
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        }
    }

    /// Width (may be zero/negative for degenerate rects).
    #[must_use]
    pub fn width(self) -> i32 {
        self.right.saturating_sub(self.left)
    }

    /// Height (may be zero/negative for degenerate rects).
    #[must_use]
    pub fn height(self) -> i32 {
        self.bottom.saturating_sub(self.top)
    }

    /// Build a rect from an origin + extent — the `x + width` right/bottom
    /// math shared by the window-rect and WS_CLIPCHILDREN child-clip
    /// constructions (`gdi32/blit.rs`, `user32/message/synth.rs`,
    /// `user32/dialog.rs`). Saturating: the clip-construction inputs come from
    /// bounded guest window geometry.
    #[must_use]
    pub const fn from_xywh(left: i32, top: i32, width: i32, height: i32) -> Self {
        Self {
            left,
            top,
            right: left.saturating_add(width),
            bottom: top.saturating_add(height),
        }
    }

    /// Whether this rect overlaps `other` (strict, exclusive edges).
    #[must_use]
    fn intersects(self, other: Self) -> bool {
        self.left < other.right
            && other.left < self.right
            && self.top < other.bottom
            && other.top < self.bottom
    }
}

/// Subtract one child rect from a set of rects (exact decomposition).
///
/// Every input rect that overlaps `child` is replaced by the up-to-four
/// disjoint pieces outside it (left / right / above / below). Applying this
/// once per child, with non-overlapping children, leaves a set whose union is
/// exactly the destination minus the children — the WS_CLIPCHILDREN clip.
/// Does this blit write **every** logical pixel of the destination surface?
///
/// Only then may the surface be created without preserving the previous frame's
/// content — the hand-back copy in [`crate::present`] exists so a *partial*
/// painter keeps the pixels it does not touch. Erring towards `false` costs one
/// memcpy; erring towards `true` loses pixels the caller expected to stay, so
/// every uncertain case (several pieces from `WS_CLIPCHILDREN`, an empty list, a
/// rect that does not reach the edge) answers `false`.
#[cfg(all(test, debug_assertions))]
pub(crate) fn covers_whole_surface(
    rects: &[IRect],
    offset_x: i32,
    offset_y: i32,
    width: u32,
    height: u32,
) -> bool {
    let [only] = rects else {
        return false;
    };
    let left = only.left.saturating_add(offset_x);
    let top = only.top.saturating_add(offset_y);
    let right = only.right.saturating_add(offset_x);
    let bottom = only.bottom.saturating_add(offset_y);
    left <= 0
        && top <= 0
        && right >= i32::try_from(width).unwrap_or(i32::MAX)
        && bottom >= i32::try_from(height).unwrap_or(i32::MAX)
}

pub(crate) fn subtract_rect(rects: Vec<IRect>, child: IRect) -> Vec<IRect> {
    let mut out = Vec::new();
    for rect in rects {
        if !rect.intersects(child) {
            out.push(rect);
            continue;
        }
        // Left of the child, spanning the rect's full height.
        if rect.left < child.left {
            out.push(IRect {
                left: rect.left,
                top: rect.top,
                right: child.left.min(rect.right),
                bottom: rect.bottom,
            });
        }
        // Right of the child, spanning the rect's full height.
        if rect.right > child.right {
            out.push(IRect {
                left: child.right.max(rect.left),
                top: rect.top,
                right: rect.right,
                bottom: rect.bottom,
            });
        }
        // Band above the child, clipped to the child's horizontal span.
        if rect.top < child.top {
            out.push(IRect {
                left: child.left.max(rect.left),
                top: rect.top,
                right: child.right.min(rect.right),
                bottom: child.top.min(rect.bottom),
            });
        }
        // Band below the child, clipped to the child's horizontal span.
        if rect.bottom > child.bottom {
            out.push(IRect {
                left: child.left.max(rect.left),
                top: child.bottom.max(rect.top),
                right: child.right.min(rect.right),
                bottom: rect.bottom,
            });
        }
    }
    out
}

/// The smallest axis-aligned rect covering both inputs (the min/max union the
/// dirty accumulators and the label-caption scopes apply). Callers keep their
/// own empty-sentinel handling (a degenerate rect is NOT a union identity —
/// blending a (0,0,0,0) origin into a write would widen the region to the
/// surface's top-left).
#[must_use]
pub(crate) fn union_rect(lhs: IRect, rhs: IRect) -> IRect {
    IRect {
        left: lhs.left.min(rhs.left),
        top: lhs.top.min(rhs.top),
        right: lhs.right.max(rhs.right),
        bottom: lhs.bottom.max(rhs.bottom),
    }
}

/// The overlap of two rects (empty when they do not overlap).
#[must_use]
pub(crate) fn intersect_rect(lhs: IRect, rhs: IRect) -> IRect {
    IRect {
        left: lhs.left.max(rhs.left),
        top: lhs.top.max(rhs.top),
        right: lhs.right.min(rhs.right),
        bottom: lhs.bottom.min(rhs.bottom),
    }
}

/// Walk `windows` from `hwnd` to its top-level ancestor, accumulating the
/// starting window's position in the ancestor's client coordinate space.
///
/// A broken parent chain (parent not in `windows`) falls back to `hwnd` itself
/// with offset (0, 0), preserving the pre-child-model behavior for orphans.
/// Returns `None` when `hwnd` itself is unknown.
#[must_use]
pub(crate) fn ancestor_offset(
    windows: &[WindowRecord],
    hwnd: u64,
) -> Option<(crate::handles::Hwnd, i32, i32)> {
    let mut current = crate::handles::Hwnd::from(hwnd);
    let mut offset_x = 0_i32;
    let mut offset_y = 0_i32;
    loop {
        let window = windows.iter().find(|w| w.handle == current)?;
        let parent = window.parent_handle;
        if parent == crate::handles::Hwnd::NULL || parent == current {
            return Some((current, offset_x, offset_y));
        }
        if !windows.iter().any(|w| w.handle == parent) {
            return Some((current, offset_x, offset_y));
        }
        offset_x = offset_x.saturating_add(window.x);
        offset_y = offset_y.saturating_add(window.y);
        current = parent;
    }
}

/// Whether `hwnd` is a child that cannot be seen because it, or a window it is
/// inside of, is hidden. Windows gives such a child no visible region.
#[must_use]
pub(crate) fn is_hidden_child(windows: &[WindowRecord], hwnd: crate::handles::Hwnd) -> bool {
    let mut current = hwnd;
    loop {
        let Some(window) = windows.iter().find(|w| w.handle == current) else {
            return false;
        };
        let parent = window.parent_handle;
        if parent == crate::handles::Hwnd::NULL || parent == current {
            return current != hwnd && !window.visible;
        }
        if !window.visible {
            return true;
        }
        current = parent;
    }
}

/// The part of a child that the windows around it leave visible, from its own
/// corner; `None` when that is nothing.
fn shown_part(windows: &[WindowRecord], hwnd: crate::handles::Hwnd) -> Option<IRect> {
    let find = |handle| windows.iter().find(|window| window.handle == handle);
    let mut window = find(hwnd)?;
    let mut shown = IRect::from_xywh(0, 0, window.width, window.height);
    let (mut left, mut top) = (0_i32, 0_i32);
    while window.style & crate::user32::WS_CHILD != 0
        && let Some(parent) = find(window.parent_handle)
    {
        left = left.saturating_sub(window.x);
        top = top.saturating_sub(window.y);
        let around = IRect::from_xywh(left, top, parent.width, parent.height);
        shown = intersect_rect(shown, around);
        window = parent;
    }
    (shown.width() > 0 && shown.height() > 0).then_some(shown)
}

/// [`resolve_window_ancestor`] for a window that something is drawn into:
/// `None` for a hidden child, whose pixels would land on the windows that are
/// shown, and the size cut to what its parents show.
///
/// shortcut: a child that starts left of or above its parent still draws there;
/// carry the whole rectangle in [`ResolvedWindow`] when a scrolled pane shows it.
pub(crate) fn resolve_drawn_window(state: &mut WinApiState, hwnd: u64) -> Option<ResolvedWindow> {
    let windows = &state.window_state().windows;
    if is_hidden_child(windows, crate::handles::Hwnd::from(hwnd)) {
        return None;
    }
    let is_child = |window: &WindowRecord| window.style & crate::user32::WS_CHILD != 0;
    let handle = crate::handles::Hwnd::from(hwnd);
    let child = windows.iter().find(|window| window.handle == handle);
    let shown = if child.is_some_and(is_child) {
        Some(shown_part(windows, handle)?)
    } else {
        None
    };
    let mut resolved = resolve_window_ancestor(state, hwnd)?;
    if let Some(shown) = shown {
        let cut = |side: u32, end: i32| side.min(end.unsigned_abs());
        resolved.dc_w = cut(resolved.dc_w, shown.right);
        resolved.dc_h = cut(resolved.dc_h, shown.bottom);
    }
    Some(resolved)
}

/// Destination surface info for a window DC or a control paint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ResolvedWindow {
    /// Top-level ancestor whose present surface receives the pixels.
    pub hwnd: crate::handles::Hwnd,
    /// Ancestor client size — the surface dimensions.
    pub width: u32,
    /// Ancestor client size — the surface dimensions.
    pub height: u32,
    /// Position of the DC's window within the ancestor client space.
    pub offset_x: i32,
    /// Position of the DC's window within the ancestor client space.
    pub offset_y: i32,
    /// The DC's own window handle (for the WS_CLIPCHILDREN child lookup).
    pub dc_window: crate::handles::Hwnd,
    /// The DC window's own client size — the destination clip bounds.
    pub dc_w: u32,
    /// The DC window's own client size — the destination clip bounds.
    pub dc_h: u32,
}

/// Resolve a window to its top-level ancestor surface + relative offset.
///
/// Children composite into the ancestor's surface at the accumulated
/// parent-relative offset, so a child's `BitBlt(0,0,…)` lands where the child
/// sits inside the top-level window.
pub(crate) fn resolve_window_ancestor(
    state: &mut WinApiState,
    hwnd: u64,
) -> Option<ResolvedWindow> {
    let (mut top_hwnd, mut offset_x, mut offset_y) =
        ancestor_offset(&state.window_state().windows, hwnd)?;
    // An adopted window left this process's tree for another process's.
    if top_hwnd.as_u64() != hwnd && crate::present::peer_windows::is_adopted(hwnd) {
        (top_hwnd, offset_x, offset_y) = (crate::handles::Hwnd::from(hwnd), 0, 0);
    }
    let (w, h) = crate::user32::window_client_size(state, top_hwnd.as_u64());
    let (dc_w, dc_h) = crate::user32::window_client_size(state, hwnd);
    Some(ResolvedWindow {
        hwnd: top_hwnd,
        width: u32::try_from(w.max(1)).unwrap_or(1),
        height: u32::try_from(h.max(1)).unwrap_or(1),
        offset_x,
        offset_y,
        dc_window: crate::handles::Hwnd::from(hwnd),
        dc_w: u32::try_from(dc_w.max(1)).unwrap_or(1),
        dc_h: u32::try_from(dc_h.max(1)).unwrap_or(1),
    })
}

/// Resolve a DC handle to the destination surface it paints into.
///
/// `DcKind::Window` surfaces live on the top-level ancestor (children
/// composite at their offset); memory and screen DCs have no writable
/// destination and resolve to `None`.
pub(crate) fn resolve_dest_info(state: &mut WinApiState, dc_handle: u64) -> Option<ResolvedWindow> {
    let dc = state
        .gdi_state()
        .find_dc(crate::handles::Hdc::from(dc_handle))?
        .clone();
    match dc.kind {
        DcKind::Window(hwnd) => resolve_drawn_window(state, hwnd.as_u64()),
        DcKind::Memory | DcKind::Screen => None,
        // Print DCs have no window destination — P1a rasterizes them on the
        // page canvas only (see gdi32::print).
        DcKind::Print(_) => None,
    }
}

/// Destination fill/blit rects for a BitBlt-style operation, in the DC
/// window's local coordinates.
///
/// The requested rect is clipped to the DC window's client area, then — when
/// the window has `WS_CLIPCHILDREN` — each visible child's rect is subtracted
/// so a parent repaint cannot erase its children.
pub(super) fn dest_rects(
    state: &mut WinApiState,
    dest_window: &ResolvedWindow,
    x: i32,
    y: i32,
    cx: i32,
    cy: i32,
) -> Vec<IRect> {
    let dest_w = i32::try_from(dest_window.dc_w).unwrap_or(i32::MAX);
    let dest_h = i32::try_from(dest_window.dc_h).unwrap_or(i32::MAX);
    let Some((dx, dy, _sx, _sy, clip_w, clip_h)) =
        clip_blit_rect(dest_w, dest_h, i32::MAX, i32::MAX, x, y, x, y, cx, cy)
    else {
        return Vec::new();
    };
    let mut rects = vec![IRect {
        left: dx,
        top: dy,
        right: dx.saturating_add(clip_w),
        bottom: dy.saturating_add(clip_h),
    }];
    let dc_style = state
        .window_state()
        .windows
        .iter()
        .find(|w| w.handle == dest_window.dc_window)
        .map_or(0, |w| w.style);
    if dc_style & WS_CLIPCHILDREN != 0 {
        let children: Vec<IRect> = state
            .window_state()
            .windows
            .iter()
            .filter(|w| w.parent_handle == dest_window.dc_window && w.visible)
            .map(|w| IRect::from_xywh(w.x, w.y, w.width, w.height))
            .collect();
        for child in children {
            rects = subtract_rect(rects, child);
        }
    }
    for sibling in rects_above(state.window_state(), dest_window.dc_window) {
        rects = subtract_rect(rects, sibling);
    }
    rects
}

/// The windows that cover `hwnd` where `WS_CLIPSIBLINGS` keeps it, or a window
/// it is inside of, from drawing: rectangles from the corner of `hwnd`.
///
/// shortcut: only blits and fills keep out of them; clip text and icons too when
/// a program draws those on a covered window without a buffer.
fn rects_above(state: &crate::state::WindowState, hwnd: crate::handles::Hwnd) -> Vec<IRect> {
    let find = |handle| state.windows.iter().find(|w| w.handle == handle);
    let mut above = Vec::new();
    let (mut left, mut top) = (0_i32, 0_i32);
    let mut current = find(hwnd);
    while let Some(window) = current
        && window.style & crate::user32::WS_CHILD != 0
    {
        left = left.saturating_sub(window.x);
        top = top.saturating_sub(window.y);
        if window.style & WS_CLIPSIBLINGS != 0 {
            let rank = state.child_rank(window.handle.as_u64());
            let covers = |other: &&WindowRecord| {
                other.parent_handle == window.parent_handle
                    && other.visible
                    && state.child_rank(other.handle.as_u64()) < rank
            };
            above.extend(state.windows.iter().filter(covers).map(|other| {
                let (x, y) = (left.saturating_add(other.x), top.saturating_add(other.y));
                IRect::from_xywh(x, y, other.width, other.height)
            }));
        }
        current = find(window.parent_handle);
    }
    above
}

/// A resolved 32-bpp DIB surface behind an HDC.
///
/// Shared by the GDI32 blit paths and MSIMG32: the DC record must have a
/// bitmap selected and that bitmap must be a 32-bpp `CreateDIBSection`
/// record; `None` otherwise. Width/height are always positive (saturated at
/// `i32::MAX`: the old `as` wrapped i32::MIN's magnitude negative).
pub(crate) struct ResolvedDib {
    /// Guest VA of the pixel buffer.
    pub bits_va: u64,
    /// Row stride in bytes.
    pub stride: i32,
    /// Pixel width (always positive).
    pub width: i32,
    /// Pixel height (always positive).
    pub height: i32,
    /// `true` = top-down (buffer row 0 is the top); `false` = bottom-up.
    pub top_down: bool,
}

/// Resolve an HDC to its selected 32-bpp DIB (shared blit/MSIMG32 resolver).
pub(crate) fn resolve_32bpp_dib(
    state: &mut crate::WinApiState,
    dc_handle: u64,
) -> Option<ResolvedDib> {
    let dib = {
        let gdi = state.gdi_state();
        let dc = gdi.find_dc(crate::handles::Hdc::from(dc_handle))?;
        gdi.find_dib(dc.selected_bitmap?)?.clone()
    };
    if dib.bit_count != 32 {
        return None;
    }
    // Saturate at i32::MAX: the old `as` wrapped i32::MIN's magnitude negative.
    Some(ResolvedDib {
        bits_va: dib.bits_va,
        stride: dib.stride,
        width: i32::try_from(dib.width.unsigned_abs()).unwrap_or(i32::MAX),
        height: i32::try_from(dib.height.unsigned_abs()).unwrap_or(i32::MAX),
        top_down: dib.height < 0,
    })
}

/// Resolve a source DC to (bits_va, stride, src_w, src_h, top_down).
fn resolve_src_info(
    state: &mut crate::WinApiState,
    dc_handle: u64,
) -> Option<(u64, i32, i32, i32, bool)> {
    let dib = resolve_32bpp_dib(state, dc_handle)?;
    Some((dib.bits_va, dib.stride, dib.width, dib.height, dib.top_down))
}

// Reusable scratch buffer for the one-shot `mem_read` of a blit span.
//
// Growth-only: the buffer is resized only when a span needs more bytes and
// never shrunk, so repeated BitBlt calls in a repaint cycle stop
// re-allocating after the first, largest blit. The guest paints on a single
// thread (WM_PAINT cycles run on the GUI thread), so a thread_local needs no
// state changes. `mem_read` and `mask_bgra_to_0rgb` are leaf operations that
// never re-enter blit, so the `RefCell` borrow inside the closure cannot
// alias.
std::thread_local! {
    static BLIT_SCRATCH: std::cell::RefCell<Vec<u8>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Run `f` with a scratch slice of exactly `span_len` bytes.
///
/// Only the span prefix of a reused (larger) buffer is exposed — handing
/// callers the whole buffer would make `mem_read` read guest bytes past the
/// blit span.
fn with_blit_scratch<R>(span_len: usize, f: impl FnOnce(&mut [u8]) -> R) -> R {
    BLIT_SCRATCH.with(|cell| {
        let mut guard = cell.borrow_mut();
        if guard.len() < span_len {
            guard.resize(span_len, 0);
        }
        // resize-if-needed guarantees len >= span_len; the fallback is for the
        // impossible case and degrades the blit to a no-op rather than
        // panicking.
        let Some(scratch) = guard.get_mut(..span_len) else {
            return f(&mut []);
        };
        f(scratch)
    })
}

/// Copy 32-bpp pixels from guest memory into a destination surface row buffer.
// Wide signature: one blit row needs source geometry + dest surface + clip.
#[allow(clippy::too_many_arguments)]
fn blit_row(
    engine: &mut dyn wie_cpu::CpuEngine,
    src_va: u64,
    src_stride: i32,
    src_x: i32,
    src_y: i32,
    src_h: i32,
    top_down: bool,
    dest: &mut [u32],
    dest_stride: u32,
    dest_x: i32,
    dest_y: i32,
    width: i32,
    height: i32,
) {
    let row_bytes = usize::try_from(width).unwrap_or(0).saturating_mul(4);
    if row_bytes == 0 {
        return;
    }

    let row_count = usize::try_from(height).unwrap_or(0);
    let src_stride_us = usize::try_from(src_stride).unwrap_or(0);
    if row_count == 0 || row_bytes > src_stride_us {
        return; // malformed source; skip rather than over-read
    }

    let src_x_us = usize::try_from(src_x).unwrap_or(0);
    let src_y_us = usize::try_from(src_y).unwrap_or(0);
    let src_h_us = usize::try_from(src_h).unwrap_or(0);
    let dest_stride_us = usize::try_from(dest_stride).unwrap_or(0);
    let dest_x_us = usize::try_from(dest_x).unwrap_or(0);
    let dest_y_us = usize::try_from(dest_y).unwrap_or(0);
    let width_us = usize::try_from(width).unwrap_or(0);

    // First guest row covered by the span (guest row coordinates).
    let span_first = if top_down {
        src_y_us
    } else {
        src_h_us
            .saturating_sub(1)
            .saturating_sub(src_y_us)
            .saturating_sub(row_count.saturating_sub(1))
    };
    let span_va = src_va
        .saturating_add(u64::try_from(span_first.saturating_mul(src_stride_us)).unwrap_or(0))
        .saturating_add(u64::try_from(src_x_us.saturating_mul(4)).unwrap_or(0));
    let span_len = row_count.saturating_mul(src_stride_us);

    // Zero-copy fast path: when the span is contiguous within one arena,
    // `host_slice` borrows it directly without a guest→scratch copy.
    // Otherwise fall back to a chunked scratch copy (≈64 rows / ~500 KB)
    // to keep the working set in L2 instead of pulling the full ~8 MB.
    if let Some(host_slice) = engine.host_slice(span_va, span_len) {
        for row in 0..row_count {
            let span_row = if top_down {
                row
            } else {
                row_count.saturating_sub(1).saturating_sub(row)
            };
            let src_off = span_row.saturating_mul(src_stride_us);
            let Some(row_slice) = host_slice.get(src_off..src_off.saturating_add(row_bytes)) else {
                return;
            };
            let dst_row = dest_y_us.saturating_add(row);
            let dst_offset = dst_row
                .saturating_mul(dest_stride_us)
                .saturating_add(dest_x_us);
            let dst_end = dst_offset.saturating_add(width_us).min(dest.len());
            let Some(dst_slice) = dest.get_mut(dst_offset..dst_end) else {
                return;
            };
            mask_bgra_to_0rgb(dst_slice, row_slice);
        }
        return;
    }

    // Chunked fallback for spans crossing an arena boundary.
    const CHUNK_ROWS: usize = 64;
    let mut chunk_start = 0_usize;
    while chunk_start < row_count {
        let chunk_ch = (row_count.saturating_sub(chunk_start)).min(CHUNK_ROWS);
        let chunk_span_va = if top_down {
            span_va.saturating_add(
                u64::try_from(chunk_start.saturating_mul(src_stride_us)).unwrap_or(0),
            )
        } else {
            let guest_off = row_count
                .saturating_sub(chunk_start)
                .saturating_sub(chunk_ch);
            span_va
                .saturating_add(u64::try_from(guest_off.saturating_mul(src_stride_us)).unwrap_or(0))
        };
        let chunk_span_len = chunk_ch.saturating_mul(src_stride_us);
        let mut failed = false;
        with_blit_scratch(chunk_span_len, |scratch| {
            if engine.mem_read(chunk_span_va, scratch).is_err() {
                failed = true;
                return;
            }
            for row_in_chunk in 0..chunk_ch {
                let row = chunk_start.saturating_add(row_in_chunk);
                let scratch_off = if top_down {
                    row_in_chunk.saturating_mul(src_stride_us)
                } else {
                    // Guest rows within the chunk are sequential; dest rows
                    // are reversed, so offset counts from the chunk's end.
                    chunk_ch
                        .saturating_sub(1)
                        .saturating_sub(row_in_chunk)
                        .saturating_mul(src_stride_us)
                };
                let Some(row_slice) =
                    scratch.get(scratch_off..scratch_off.saturating_add(row_bytes))
                else {
                    failed = true;
                    return;
                };
                let dst_row = dest_y_us.saturating_add(row);
                let dst_offset = dst_row
                    .saturating_mul(dest_stride_us)
                    .saturating_add(dest_x_us);
                let dst_end = dst_offset.saturating_add(width_us).min(dest.len());
                let Some(dst_slice) = dest.get_mut(dst_offset..dst_end) else {
                    failed = true;
                    return;
                };
                mask_bgra_to_0rgb(dst_slice, row_slice);
            }
        });
        if failed {
            return;
        }
        chunk_start = chunk_start.saturating_add(chunk_ch);
    }
}

/// Fill a rectangular region of a surface with a constant color.
///
/// `publish == false` is used by control painting: the control's WM_PAINT
/// draws into the ancestor surface without publishing — the ancestor's own
/// WM_PAINT BitBlt publishes the composite frame.
///
/// The written rect (clipped to the surface) is unioned into the surface's
/// dirty accumulator, so the next publish reports exactly the repainted
/// region.
// Wide signature: one rect fill carries the surface dims + rect + color.
#[allow(clippy::too_many_arguments)]
pub(crate) fn fill_rect_surface(
    state: &mut crate::WinApiState,
    hwnd: crate::handles::Hwnd,
    dest_w: u32,
    dest_h: u32,
    x: i32,
    y: i32,
    cx: i32,
    cy: i32,
    color: u32,
) {
    state.ensure_surface(hwnd, dest_w, dest_h);
    if let Some(surf) = state.surface_mut(hwnd) {
        // Row pitch vs logical width: the surface buffer is pitch-padded
        // (ADR-0001), so rows start at `row * stride`; the written-rect clip
        // below stays in LOGICAL coordinates.
        let pitch = usize::try_from(surf.stride).unwrap_or(0);
        let logical_w = usize::try_from(surf.width).unwrap_or(0);
        let row_bytes = usize::try_from(cx.max(0)).unwrap_or(0);
        let dest_y_s = usize::try_from(y.max(0)).unwrap_or(0);
        let dest_x_s = usize::try_from(x.max(0)).unwrap_or(0);
        let h = usize::try_from(cy.max(0)).unwrap_or(0);
        let surf_height = usize::try_from(surf.height).unwrap_or(0);
        for row in dest_y_s..dest_y_s.saturating_add(h).min(surf_height) {
            let start = row.saturating_mul(pitch).saturating_add(dest_x_s);
            let end = start.saturating_add(row_bytes).min(surf.pixels.len());
            if let Some(pixels) = surf.pixels.get_mut(start..end) {
                for px in pixels {
                    *px = color;
                }
            }
        }
        // The effective written rect — the loop above clips x to the row end
        // and y to the surface height, so mirror that clip here (logical).
        let x1 = dest_x_s
            .saturating_add(row_bytes)
            .min(surf.pixels.len())
            .min(logical_w);
        let y1 = dest_y_s.saturating_add(h).min(surf_height);
        if x1 > dest_x_s && y1 > dest_y_s {
            let written = IRect {
                left: i32::try_from(dest_x_s).unwrap_or(0),
                top: i32::try_from(dest_y_s).unwrap_or(0),
                right: i32::try_from(x1).unwrap_or(0),
                bottom: i32::try_from(y1).unwrap_or(0),
            };
            state.mark_dirty(hwnd, written);
        }
    }
    // Always defer — the runtime drains pending
    // publishes once per repaint cycle at the empty-queue quiescence point,
    // so a WM_PAINT cycle's erase + BitBlt + control paints + captions emit a
    // single complete frame.
    state.publish_deferred(hwnd);
}

/// Handles `GDI32.dll!BitBlt` — real 32-bpp SRCCOPY blit to window surfaces.
/// Blits the source memory DC of `UpdateLayeredWindow` / `UpdateLayeredWindowIndirect`
/// into `hwnd`'s window surface, updating position/size when provided and marking
/// the surface dirty for presentation.
pub(crate) fn update_layered_window_surface(
    ctx: &mut HandlerContext<'_>,
    hwnd_raw: u64,
    ppt_dst: u64,
    psize: u64,
    hdc_src: u64,
    ppt_src: u64,
) -> Result<()> {
    let hwnd = crate::handles::Hwnd::from(hwnd_raw);
    let dst_pt = if ppt_dst != 0 {
        Some((
            crate::guest_memory::read_i32(ctx.engine, ppt_dst)?,
            crate::guest_memory::read_i32(ctx.engine, ppt_dst.wrapping_add(4))?,
        ))
    } else {
        None
    };
    let req_size = if psize != 0 {
        let cx = crate::guest_memory::read_i32(ctx.engine, psize)?;
        let cy = crate::guest_memory::read_i32(ctx.engine, psize.wrapping_add(4))?;
        (cx > 0 && cy > 0).then_some((cx, cy))
    } else {
        None
    };
    let (src_x, src_y) = if ppt_src != 0 {
        (
            crate::guest_memory::read_i32(ctx.engine, ppt_src)?,
            crate::guest_memory::read_i32(ctx.engine, ppt_src.wrapping_add(4))?,
        )
    } else {
        (0, 0)
    };

    let mut win_size = req_size;
    if let Some(window) = ctx
        .state
        .window_state()
        .windows
        .iter_mut()
        .find(|w| w.handle == hwnd)
    {
        if let Some((x, y)) = dst_pt {
            window.x = x;
            window.y = y;
        }
        if let Some((w, h)) = req_size {
            window.width = w;
            window.height = h;
        } else if window.width > 0 && window.height > 0 {
            win_size = Some((window.width, window.height));
        }
    }

    if hdc_src == 0 {
        return Ok(());
    }
    let Some((src_va, src_stride, src_w, src_h, top_down)) = resolve_src_info(ctx.state, hdc_src)
    else {
        return Ok(());
    };
    let (width_i, height_i) = win_size.unwrap_or((src_w.max(0), src_h.max(0)));
    if width_i <= 0 || height_i <= 0 {
        return Ok(());
    }
    let width = width_i.cast_unsigned();
    let height = height_i.cast_unsigned();
    let Some((dx, dy, sx, sy, clip_w, clip_h)) = clip_blit_rect(
        width_i, height_i, src_w, src_h, 0, 0, src_x, src_y, width_i, height_i,
    ) else {
        return Ok(());
    };

    ctx.state.ensure_surface(hwnd, width, height);
    let copied = {
        let (dest, dest_stride) = ctx
            .state
            .surface_mut(hwnd)
            .map(|s| (&mut s.pixels[..], s.stride))
            .unwrap_or((&mut [][..], 0));
        if dest.is_empty() {
            false
        } else {
            blit_row(
                ctx.engine,
                src_va,
                src_stride,
                sx,
                sy,
                src_h,
                top_down,
                dest,
                dest_stride,
                dx,
                dy,
                clip_w,
                clip_h,
            );
            true
        }
    };
    if copied {
        ctx.state
            .mark_dirty(hwnd, IRect::from_xywh(dx, dy, clip_w, clip_h));
    }
    Ok(())
}

pub fn handle_bit_blt(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let hdc_dst = read_arg(engine, ArgReg::Rcx, "BitBlt")?;
    let x = low_i32(read_arg(engine, ArgReg::Rdx, "BitBlt")?, "BitBlt x")?;
    let y = low_i32(read_arg(engine, ArgReg::R8, "BitBlt")?, "BitBlt y")?;
    let cx = low_i32(read_arg(engine, ArgReg::R9, "BitBlt")?, "BitBlt cx")?;
    let cy = low_i32(arg(engine, 4)?, "BitBlt cy").context("failed to read BitBlt cy")?;
    let hdc_src = arg(engine, 5).context("failed to read BitBlt hdcSrc")?;
    let x1 = low_i32(arg(engine, 6)?, "BitBlt x1").context("failed to read BitBlt x1")?;
    let y1 = low_i32(arg(engine, 7)?, "BitBlt y1").context("failed to read BitBlt y1")?;
    let rop_raw = low_i32(arg(engine, 8)?, "BitBlt rop").context("failed to read BitBlt rop")?;
    // The high byte holds flags (`CAPTUREBLT`, `NOMIRRORBITMAP`) that change
    // nothing here.
    let rop = rop_raw.cast_unsigned() & 0x00FF_FFFF;

    tracing::trace!(target: "wiegui", x, y, cx, cy, rop, "BitBlt");

    let (to, from) = ((x, y, cx, cy), (x1, y1, cx, cy));
    if rop != SRCCOPY && rop != BLACKNESS && rop != WHITENESS {
        let source = Some((Source::Dc(hdc_src), from));
        let _drawn = canvas::raster(ctx, hdc_dst, to, source, rop)?;
        return ctx.finish(1);
    }

    // BLACKNESS / WHITENESS: solid fill, no source needed.
    if rop == BLACKNESS || rop == WHITENESS {
        let color = if rop == BLACKNESS { 0 } else { 0x00FF_FFFF };
        if let Some(dest_window) = resolve_dest_info(state, hdc_dst) {
            for rect in dest_rects(state, &dest_window, x, y, cx, cy) {
                fill_rect_surface(
                    state,
                    dest_window.hwnd,
                    dest_window.width,
                    dest_window.height,
                    rect.left.saturating_add(dest_window.offset_x),
                    rect.top.saturating_add(dest_window.offset_y),
                    rect.width(),
                    rect.height(),
                    color,
                );
            }
        } else {
            super::text::fill_bitmap(
                engine,
                state,
                hdc_dst,
                IRect::from_xywh(x, y, cx, cy),
                color,
            )?;
        }
        return ctx.finish(1);
    }

    // SRCCOPY path: read from source DIB, write to destination surface.
    let src_resolved =
        crate::gdi32::blit_stages::timed_resolve_src(|| resolve_src_info(state, hdc_src));
    let Some((src_va, src_stride, src_w, src_h, top_down)) = src_resolved else {
        let dc_bitmap = {
            let gdi = state.gdi_state();
            gdi.find_dc(crate::handles::Hdc::from(hdc_src))
                .map(|dc| dc.selected_bitmap.map(|b| b.as_u64()))
        };
        tracing::debug!(
            target: "wie_gdi",
            hdc_src = format_args!("0x{hdc_src:#x}"),
            dc_found = dc_bitmap.is_some(),
            selected_bitmap = ?dc_bitmap.flatten(),
            "BitBlt: not a 32-bit source"
        );
        let source = Some((Source::Dc(hdc_src), from));
        let _drawn = canvas::raster(ctx, hdc_dst, to, source, rop)?;
        return ctx.finish(1);
    };
    let dest_resolved =
        crate::gdi32::blit_stages::timed_resolve_dst(|| resolve_dest_info(state, hdc_dst));
    let Some(dest_window) = dest_resolved else {
        // A bitmap rather than a window.
        let source = Some((Source::Dc(hdc_src), from));
        if !canvas::raster(ctx, hdc_dst, to, source, rop)? {
            crate::gdi32::blit_stages::note_nothing("no destination info for the DC");
        }
        return ctx.finish(1);
    };

    // Clip. Window sizes beyond i32::MAX (unreachable for real screens)
    // saturate positive instead of wrapping negative like the old `as`.
    let dest_w_i = i32::try_from(dest_window.dc_w).unwrap_or(i32::MAX);
    let dest_h_i = i32::try_from(dest_window.dc_h).unwrap_or(i32::MAX);
    let Some((dx, dy, sx, sy, clip_w, clip_h)) =
        clip_blit_rect(dest_w_i, dest_h_i, src_w, src_h, x, y, x1, y1, cx, cy)
    else {
        return ctx.finish(1);
    };

    // WS_CLIPCHILDREN: decompose the dest rect around visible children so a
    // parent repaint cannot erase its controls.
    let mut rects = vec![IRect {
        left: dx,
        top: dy,
        right: dx.saturating_add(clip_w),
        bottom: dy.saturating_add(clip_h),
    }];
    let dc_style = state
        .window_state()
        .windows
        .iter()
        .find(|w| w.handle == dest_window.dc_window)
        .map_or(0, |w| w.style);
    if dc_style & WS_CLIPCHILDREN != 0 {
        let children: Vec<IRect> = state
            .window_state()
            .windows
            .iter()
            .filter(|w| w.parent_handle == dest_window.dc_window && w.visible)
            .map(|w| IRect::from_xywh(w.x, w.y, w.width, w.height))
            .collect();
        for child in children {
            rects = subtract_rect(rects, child);
        }
    }

    // Ensure destination surface.
    //
    // Measured, and deliberately left alone: a full-surface blit could pass
    // `full_repaint` here and skip the hand-back copy that keeps a partial
    // painter's base intact (233 us/call = the 7.9 MB memcpy at 1726x1146).
    // Tried, and it is *not* a win in the configuration this guest runs in: with
    // `present_enqueued=0` the channel hands back no spare buffer, so
    // `ensure_surface_inner` falls into its `vec![0u32; needed]` arm and the
    // copy becomes first-touch page faults on the row writes instead — `rows`
    // went 365 -> 813 us against `ensure_surface` 233 -> 75 us, worse in total.
    // Skipping the copy only pays when a spare is actually recycled, which is a
    // property of the presenter, not of the blit.
    crate::gdi32::blit_stages::timed_ensure_surface(|| {
        state.ensure_surface(dest_window.hwnd, dest_window.width, dest_window.height);
    });

    // B9(c): time the mask copy (copy ①) — only when frame timing is enabled.
    let blit_t0 = crate::present::frame_timing_enabled().then(std::time::Instant::now);

    // Sampled source-pixel probe: is the guest framebuffer carrying real
    // content, or is every frame blank? Every 512th blit logs three pixels
    // (top-left, centre, bottom-right of the clipped rect).
    {
        use std::cell::Cell;
        thread_local!(static BLIT_N: Cell<u64> = const { Cell::new(0) });
        let blit_count = BLIT_N.with(|c| c.replace(c.get().wrapping_add(1)));
        if blit_count.is_multiple_of(512) {
            let mut read_source_pixel = |pixel_x: i32, pixel_y: i32| -> u32 {
                let va = src_va
                    .wrapping_add(i64::from(pixel_y).wrapping_mul(i64::from(src_stride)) as u64)
                    .wrapping_add(i64::from(pixel_x).wrapping_mul(4) as u64);
                let mut pixel_bytes = [0_u8; 4];
                if engine.mem_read(va, &mut pixel_bytes).is_ok() {
                    u32::from_le_bytes(pixel_bytes)
                } else {
                    0xDEAD_BEEF
                }
            };
            let mid_x = sx + clip_w / 2;
            let mid_y = sy + clip_h / 2;
            tracing::debug!(
                target: "wie_gdi",
                blit_count,
                tl = format_args!("0x{:08x}", read_source_pixel(sx, sy)),
                mid = format_args!("0x{:08x}", read_source_pixel(mid_x, mid_y)),
                br = format_args!("0x{:08x}", read_source_pixel(sx + clip_w - 1, sy + clip_h - 1)),
                "BitBlt source pixels"
            );
        }
    }

    // Blit rows: scope the dest borrow so we can re-borrow state for publish.
    let copied = crate::gdi32::blit_stages::timed_rows(|| {
        // The dest pitch is the surface stride (64-padded); `dest_window.width` is
        // the LOGICAL width and must not be used to index rows.
        let (dest, dest_stride) = state
            .surface_mut(dest_window.hwnd)
            .map(|s| (&mut s.pixels[..], s.stride))
            .unwrap_or((&mut [][..], 0));
        if dest.is_empty() {
            return false;
        }
        for rect in &rects {
            let rect_w = rect.width();
            let rect_h = rect.height();
            if rect_w <= 0 || rect_h <= 0 {
                continue;
            }

            // Each piece keeps its alignment to the source DIB.
            let piece_src_x = sx.saturating_add(rect.left.saturating_sub(dx));
            let piece_src_y = sy.saturating_add(rect.top.saturating_sub(dy));
            let surface_x = rect.left.saturating_add(dest_window.offset_x);
            let surface_y = rect.top.saturating_add(dest_window.offset_y);
            blit_row(
                engine,
                src_va,
                src_stride,
                piece_src_x,
                piece_src_y,
                src_h,
                top_down,
                dest,
                dest_stride,
                surface_x,
                surface_y,
                rect_w,
                rect_h,
            );
        }
        true
    });
    if !copied {
        crate::gdi32::blit_stages::note_nothing("destination surface is empty");
        return ctx.finish(1);
    }
    // The blit wrote the union of the (WS_CLIPCHILDREN-clipped) dest pieces
    // into the ancestor surface — report it as the repainted region so the
    // next publish uploads only it. Over-marking a row `blit_row` skipped is
    // safe; under-marking is what would corrupt the GPU staging.
    {
        let dirty = rects.iter().fold(None::<IRect>, |acc, rect| {
            if rect.width() <= 0 || rect.height() <= 0 {
                return acc;
            }
            let piece = IRect {
                left: rect.left.saturating_add(dest_window.offset_x),
                top: rect.top.saturating_add(dest_window.offset_y),
                right: rect.right.saturating_add(dest_window.offset_x),
                bottom: rect.bottom.saturating_add(dest_window.offset_y),
            };
            Some(match acc {
                None => piece,
                Some(union) => union_rect(union, piece),
            })
        });
        crate::gdi32::blit_stages::timed_publish(|| {
            if let Some(dirty) = dirty {
                state.mark_dirty(dest_window.hwnd, dirty);
            }
        });
    }

    if let Some(t0) = blit_t0 {
        state.record_blit_copy(t0.elapsed().as_nanos());
    }

    // B3.6: defer the publish to the repaint-cycle boundary (one frame per
    // full cycle). The surface buffer stays put and the dirty accumulator
    // keeps unioning until the drain, so the published frame is the
    // fully-painted composite with the union region.
    crate::gdi32::blit_stages::timed_publish(|| state.publish_deferred(dest_window.hwnd));

    ctx.finish(1)
}

/// Handles `GDI32.dll!StretchBlt(dst, x, y, width, height, src, x, y, width,
/// height, rop)`.
pub fn handle_stretch_blt(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let mut int = |index| low_i32(arg(ctx.engine, index)?, "StretchBlt");
    let to = (int(1)?, int(2)?, int(3)?, int(4)?);
    let from = (int(6)?, int(7)?, int(8)?, int(9)?);
    let rop = int(10)?.cast_unsigned();
    let (hdc_dst, hdc_src) = (arg(ctx.engine, 0)?, arg(ctx.engine, 5)?);
    let source = Some((Source::Dc(hdc_src), from));
    let _drawn = canvas::raster(ctx, hdc_dst, to, source, rop)?;
    ctx.finish(1)
}

/// Handles `GDI32.dll!PatBlt` — fills the rectangle with the DC's current
/// brush color.
pub fn handle_pat_blt(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let hdc = read_arg(engine, ArgReg::Rcx, "PatBlt")?;
    let x = low_i32(read_arg(engine, ArgReg::Rdx, "PatBlt")?, "PatBlt x")?;
    let y = low_i32(read_arg(engine, ArgReg::R8, "PatBlt")?, "PatBlt y")?;
    let cx = low_i32(read_arg(engine, ArgReg::R9, "PatBlt")?, "PatBlt cx")?;
    let cy = low_i32(arg(engine, 4)?, "PatBlt cy").context("failed to read PatBlt cy")?;
    let rop = low_i32(arg(engine, 5)?, "PatBlt rop").context("failed to read PatBlt rop")?;
    if rop.cast_unsigned() != PATCOPY {
        let _drawn = canvas::raster(ctx, hdc, (x, y, cx, cy), None, rop.cast_unsigned())?;
        return ctx.finish(1);
    }

    // A DC's default brush is WHITE_BRUSH, mirroring real GDI.
    let selected_brush = state
        .gdi_state()
        .find_dc(crate::handles::Hdc::from(hdc))
        .and_then(|dc| dc.selected_brush)
        .unwrap_or(crate::handles::Hbrush::from(
            crate::gdi32::state::STOCK_WHITE_BRUSH_HANDLE,
        ));

    if let Some(color) = brush_color(state, selected_brush)
        && !super::text::fill_bitmap(engine, state, hdc, IRect::from_xywh(x, y, cx, cy), color)?
        && let Some(dest_window) = resolve_dest_info(state, hdc)
    {
        for rect in dest_rects(state, &dest_window, x, y, cx, cy) {
            fill_rect_surface(
                state,
                dest_window.hwnd,
                dest_window.width,
                dest_window.height,
                rect.left.saturating_add(dest_window.offset_x),
                rect.top.saturating_add(dest_window.offset_y),
                rect.width(),
                rect.height(),
                color,
            );
        }
    }

    // NULL_BRUSH / unknown DC: no pixels change, but PatBlt still succeeds.
    ctx.finish(1)
}

/// Whether `hdc` came from `CreateCompatibleDC`.
pub(crate) fn is_memory_dc(state: &mut WinApiState, hdc: u64) -> bool {
    let dc = state.gdi_state().find_dc(crate::handles::Hdc::from(hdc));
    dc.is_some_and(|dc| matches!(dc.kind, super::state::DcKind::Memory))
}

/// Fill `area` of the bitmap or window a DC draws on; `false` for a DC that has
/// neither.
pub(crate) fn fill_area(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    hdc: u64,
    area: IRect,
    color: u32,
) -> Result<bool> {
    if super::text::fill_bitmap(engine, state, hdc, area, color)? {
        return Ok(true);
    }
    let Some(target) = resolve_dest_info(state, hdc) else {
        return Ok(false);
    };
    let (width, height) = (area.width(), area.height());
    for rect in dest_rects(state, &target, area.left, area.top, width, height) {
        fill_rect_surface(
            state,
            target.hwnd,
            target.width,
            target.height,
            rect.left.saturating_add(target.offset_x),
            rect.top.saturating_add(target.offset_y),
            rect.width(),
            rect.height(),
            color,
        );
    }
    Ok(true)
}

/// Handles `GDI32.dll!FillRect` — fills the RECT with the given brush.
pub fn handle_fill_rect(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let hdc = read_arg(engine, ArgReg::Rcx, "FillRect")?;
    let rect_va = read_arg(engine, ArgReg::Rdx, "FillRect")?;
    let brush = read_arg(engine, ArgReg::R8, "FillRect")?;

    let mut filled = false;
    if rect_va != 0 {
        let (left, top, right, bottom) = with_typed_read::<Rect, _, _>(engine, rect_va, |rect| {
            Ok((rect.left, rect.top, rect.right, rect.bottom))
        })
        .context("failed to read RECT")?;

        if let Some(color) = brush_color(state, crate::handles::Hbrush::from(brush)) {
            let area = IRect {
                left,
                top,
                right,
                bottom,
            };
            filled = fill_area(engine, state, hdc, area, color)?;
        }
    }

    let return_value = u64::from(filled);
    ctx.finish(return_value)
}
#[cfg(test)]
mod tests {
    use super::{
        BLIT_SCRATCH, IRect, WS_CLIPSIBLINGS, ancestor_offset, is_hidden_child, rects_above,
        shown_part, subtract_rect, with_blit_scratch,
    };
    use crate::WindowRecord;
    use crate::handles::Hwnd;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> IRect {
        IRect {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn ancestor_offset_top_level_is_identity() {
        let windows = vec![WindowRecord {
            handle: Hwnd::from(1),
            ..Default::default()
        }];
        assert_eq!(ancestor_offset(&windows, 1), Some((Hwnd::from(1), 0, 0)));
    }

    #[test]
    fn ancestor_offset_sums_child_positions() {
        let windows = vec![
            WindowRecord {
                handle: Hwnd::from(1),
                ..Default::default()
            },
            WindowRecord {
                handle: Hwnd::from(2),
                parent_handle: Hwnd::from(1),
                x: 20,
                y: 30,
                ..Default::default()
            },
            WindowRecord {
                handle: Hwnd::from(3),
                parent_handle: Hwnd::from(2),
                x: 5,
                y: 7,
                ..Default::default()
            },
        ];
        assert_eq!(ancestor_offset(&windows, 3), Some((Hwnd::from(1), 25, 37)));
    }

    #[test]
    fn a_child_is_hidden_with_any_window_around_it() {
        let hidden = |shown: [bool; 3]| {
            let windows: Vec<_> = (1..)
                .zip(shown)
                .map(|(handle, visible)| WindowRecord {
                    handle: Hwnd::from(handle),
                    parent_handle: Hwnd::from(handle - 1),
                    visible,
                    ..Default::default()
                })
                .collect();
            [1, 2, 3].map(|handle| is_hidden_child(&windows, Hwnd::from(handle)))
        };
        assert_eq!(hidden([true, true, true]), [false, false, false]);
        assert_eq!(hidden([true, true, false]), [false, false, true]);
        assert_eq!(hidden([true, false, true]), [false, true, true]);
        // A hidden top-level window is still drawn into, its children are not.
        assert_eq!(hidden([false, true, true]), [false, true, true]);
    }

    #[test]
    fn a_sibling_above_keeps_its_pixels() {
        let window = |handle: u64, parent: u64, x, width, style| WindowRecord {
            handle: Hwnd::from(handle),
            parent_handle: Hwnd::from(parent),
            style: style | crate::user32::WS_CHILD,
            x,
            width,
            height: 20,
            visible: true,
            ..Default::default()
        };
        let mut state = crate::test_support::test_state();
        let state = state.window_state();
        state.windows = vec![
            window(11, 10, 0, 50, WS_CLIPSIBLINGS),
            window(12, 10, 30, 50, WS_CLIPSIBLINGS),
            window(13, 12, 5, 10, 0),
        ];
        let above =
            |state: &mut crate::state::WindowState, handle| rects_above(state, Hwnd::from(handle));
        // The older sibling is on top, also for what is inside the other one.
        assert!(above(state, 11).is_empty());
        assert_eq!(above(state, 12), [rect(-30, 0, 20, 20)]);
        assert_eq!(above(state, 13), [rect(-35, 0, 15, 20)]);
        state.restack_child(12, 0);
        assert_eq!(above(state, 11), [rect(30, 0, 80, 20)]);
        assert!(above(state, 12).is_empty());
        state.restack_child(12, 1);
        assert!(above(state, 11).is_empty());
    }

    #[test]
    fn a_child_shows_no_more_than_its_parents_do() {
        let window = |handle: u64, x, y, width, height| WindowRecord {
            handle: Hwnd::from(handle),
            parent_handle: Hwnd::from(handle - 1),
            style: if handle == 1 {
                0
            } else {
                crate::user32::WS_CHILD
            },
            x,
            y,
            width,
            height,
            ..Default::default()
        };
        let mut windows = vec![
            window(1, 300, 300, 100, 100),
            window(2, 10, 60, 80, 80),
            window(3, 5, 5, 200, 10),
        ];
        let shown = |windows: &[WindowRecord]| shown_part(windows, Hwnd::from(3));
        assert_eq!(shown(&windows), Some(rect(0, 0, 75, 10)));
        // Notepad++ keeps its find bar in a strip without height.
        windows[1].height = 0;
        assert_eq!(shown(&windows), None);
    }

    #[test]
    fn ancestor_offset_broken_parent_chain_falls_back() {
        let windows = vec![WindowRecord {
            handle: Hwnd::from(2),
            parent_handle: Hwnd::from(99),
            x: 20,
            y: 30,
            ..Default::default()
        }];
        assert_eq!(ancestor_offset(&windows, 2), Some((Hwnd::from(2), 0, 0)));
    }

    #[test]
    fn ancestor_offset_unknown_hwnd_is_none() {
        let windows = vec![WindowRecord {
            handle: Hwnd::from(1),
            ..Default::default()
        }];
        assert_eq!(ancestor_offset(&windows, 42), None);
    }

    #[test]
    fn subtract_rect_keeps_dest_when_child_outside() {
        let result = subtract_rect(vec![rect(0, 0, 100, 100)], rect(200, 200, 300, 300));
        assert_eq!(result, vec![rect(0, 0, 100, 100)]);
    }

    #[test]
    fn subtract_rect_centered_child_splits_into_four() {
        let result = subtract_rect(vec![rect(0, 0, 100, 100)], rect(20, 20, 80, 80));
        let total: i64 = result
            .iter()
            .map(|r| i64::from(r.width()).saturating_mul(i64::from(r.height())))
            .sum();
        assert_eq!(total, 6400); // 100×100 − 60×60
    }

    #[test]
    fn subtract_rect_covering_child_empties() {
        let result = subtract_rect(vec![rect(0, 0, 100, 100)], rect(0, 0, 100, 100));
        assert!(result.is_empty());
    }

    #[test]
    fn subtract_rect_multiple_children_keeps_exact_area() {
        let first = subtract_rect(vec![rect(0, 0, 320, 240)], rect(20, 20, 120, 50));
        let second = subtract_rect(first, rect(20, 60, 220, 90));
        let total: i64 = second
            .iter()
            .map(|r| i64::from(r.width()).saturating_mul(i64::from(r.height())))
            .sum();
        // 320×240 minus button (100×30) minus static (200×30).
        assert_eq!(total, 67_800);
    }

    #[test]
    fn blit_scratch_reuses_growth_only_buffer() {
        // Reset the thread-local so the test observes exactly its own history.
        BLIT_SCRATCH.with(|cell| cell.borrow_mut().clear());

        let mut first_len = 0;
        with_blit_scratch(1024, |s| first_len = s.len());
        let mut second_len = 0;
        with_blit_scratch(64, |s| second_len = s.len());
        let retained = BLIT_SCRATCH.with(|cell| cell.borrow().len());

        // Each call sees exactly its span — a smaller blit must not expose the
        // larger retained buffer to mem_read (that would read guest bytes past
        // the blit span) — and the buffer keeps its peak size instead of
        // re-allocating per call.
        assert_eq!(first_len, 1024);
        assert_eq!(second_len, 64);
        assert_eq!(retained, 1024);
    }
}

#[cfg(all(test, debug_assertions))]
mod cover_tests {
    use super::{IRect, covers_whole_surface};

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> IRect {
        IRect {
            left,
            top,
            right,
            bottom,
        }
    }

    /// The predicate decides whether a frame's previous content may be dropped,
    /// so its uncertain cases are pinned as firmly as its certain one.
    #[test]
    fn only_a_single_full_rect_counts_as_a_full_repaint() {
        assert!(
            covers_whole_surface(&[rect(0, 0, 100, 50)], 0, 0, 100, 50),
            "an exact full rect is a full repaint"
        );
        assert!(
            covers_whole_surface(&[rect(-10, -10, 200, 90)], 0, 0, 100, 50),
            "a rect larger than the surface still covers it"
        );
        assert!(
            covers_whole_surface(&[rect(-20, -5, 80, 45)], 20, 5, 100, 50),
            "coverage is measured in surface space, not DC space"
        );
        assert!(
            !covers_whole_surface(&[rect(0, 0, 99, 50)], 0, 0, 100, 50),
            "one pixel short is a partial repaint"
        );
        assert!(
            !covers_whole_surface(&[rect(0, 0, 40, 50), rect(60, 0, 100, 50)], 0, 0, 100, 50),
            "a rect decomposed around a child never counts as full"
        );
        assert!(
            !covers_whole_surface(&[], 0, 0, 100, 50),
            "nothing to paint is not a full repaint"
        );
    }
}
