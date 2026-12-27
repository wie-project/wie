//! BUTTON-class drawing: the face, the 1 px border, and the caption
//! mnemonic handling; check boxes, radio buttons and group boxes.
//!
//! Split out of the old `button.rs`, which despite its name also held the
//! all-control paint entry point (now `super::paint`) and the comctl32
//! status-bar painters (now `super::statusbar`).

use anyhow::Result;

use super::paint::fill_client_rect;
use super::r#static::paint_label;
use super::{
    COLOR_BTNFACE, COLOR_BTNFACE_PRESSED, COLOR_BTNSHADOW, COLOR_WINDOW, Dimension, PaintCtx,
    PaintFont, TextGeom, button_check_state, text_color,
};
use crate::gdi32::IRect;
use crate::gdi32::fill_rect_surface;
use crate::gdi32::{FontEngine, FontKey, ResolvedFont, ResolvedWindow};
use crate::user32::{BS_TYPEMASK, BST_INDETERMINATE, BST_UNCHECKED, WinApiState, find_window};

/// What a button looks like, from the type in its style.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Look {
    Push,
    Check,
    Radio,
    Group,
}

impl Look {
    pub(super) fn of(style: u32) -> Self {
        const BS_PUSHLIKE: u32 = 0x1000;
        match style & BS_TYPEMASK {
            7 => Self::Group,
            2 | 3 | 5 | 6 if style & BS_PUSHLIKE == 0 => Self::Check,
            4 | 9 if style & BS_PUSHLIKE == 0 => Self::Radio,
            _ => Self::Push,
        }
    }
}

/// Whether `window` is a group box: a frame around its siblings, which it must
/// not cover, and behind which its parent shows.
pub(crate) fn is_group_box(window: &crate::WindowRecord) -> bool {
    window.control_kind == Some(super::ControlClassKind::Button)
        && Look::of(window.style) == Look::Group
}

/// Side of the square of a check box, and of the circle of a radio button.
const MARK: i32 = 13;
/// The rows of a radio button's circle: where each starts. The lower half is the
/// upper one upside down.
const CIRCLE: [i32; 7] = [4, 2, 1, 1, 0, 0, 0];
/// The tick, a pixel column at a time: its top row in the square. It is three
/// pixels thick.
const TICK: [i32; 7] = [5, 6, 7, 6, 5, 4, 3];

/// Draw the 1 px outline of `rect`, in client coordinates.
pub(super) fn frame_rect(state: &mut WinApiState, info: &ResolvedWindow, rect: IRect, color: u32) {
    let (width, height) = (rect.width(), rect.height());
    for (x, y, width, height) in [
        (rect.left, rect.top, width, 1),
        (rect.left, rect.bottom.saturating_sub(1), width, 1),
        (rect.left, rect.top, 1, height),
        (rect.right.saturating_sub(1), rect.top, 1, height),
    ] {
        fill_client_rect(state, info, IRect::from_xywh(x, y, width, height), color);
    }
}

/// Paint a check box or a radio button: its mark, then its caption.
pub(super) fn paint_mark_button(
    ctx: &mut PaintCtx<'_>,
    info: &ResolvedWindow,
    (hwnd, caption, look): (u64, &str, Look),
    size: Dimension,
    pressed: bool,
    font: &mut PaintFont<'_>,
) -> Result<()> {
    const BS_LEFTTEXT: u32 = 0x0020;
    let whole = IRect::from_xywh(0, 0, size.width, size.height);
    fill_client_rect(ctx.state, info, whole, COLOR_BTNFACE);
    let left_text = find_window(ctx.state, hwnd).is_some_and(|w| w.style & BS_LEFTTEXT != 0);
    let checked = button_check_state(ctx.state, hwnd);
    let color = text_color(ctx.state, hwnd);
    let x = if left_text {
        size.width.saturating_sub(MARK)
    } else {
        0
    };
    let y = size.height.saturating_sub(MARK).saturating_div(2);
    let inside = if pressed {
        COLOR_BTNFACE_PRESSED
    } else {
        COLOR_WINDOW
    };
    let mut fill = |x: i32, y: i32, width: i32, height: i32, color: u32| {
        fill_client_rect(
            ctx.state,
            info,
            IRect::from_xywh(x, y, width, height),
            color,
        );
    };
    if look == Look::Radio {
        for row in 0..MARK {
            let from_edge = row.min(MARK.saturating_sub(1).saturating_sub(row));
            let start = |row: i32| {
                let row = usize::try_from(row).ok();
                row.and_then(|row| CIRCLE.get(row)).copied().unwrap_or(0)
            };
            let outer = start(from_edge);
            let width = MARK.saturating_sub(outer.saturating_mul(2));
            fill(x + outer, y + row, width, 1, COLOR_BTNSHADOW);
            if from_edge > 0 {
                // Up to the start of the row outside it, at least one pixel.
                let edge = start(from_edge - 1).saturating_sub(outer).max(1);
                fill(x + outer + edge, y + row, width - 2 * edge, 1, inside);
            }
        }
        if checked != BST_UNCHECKED {
            fill(x + 4, y + 5, 5, 3, color);
            fill(x + 5, y + 4, 3, 5, color);
        }
    } else {
        fill(x, y, MARK, MARK, COLOR_BTNSHADOW);
        fill(x + 1, y + 1, MARK - 2, MARK - 2, inside);
        if checked == BST_INDETERMINATE {
            fill(x + 3, y + 3, MARK - 6, MARK - 6, color);
        } else if checked != BST_UNCHECKED {
            for (column, top) in (3_i32..).zip(TICK) {
                fill(x + column, y + top, 1, 3, color);
            }
        }
    }
    let gap = MARK.saturating_add(5);
    let geom = TextGeom {
        tx: info
            .offset_x
            .saturating_add(if left_text { 0 } else { gap }),
        width: if left_text {
            size.width.saturating_sub(gap)
        } else {
            size.width
        },
        height: size.height,
        color,
    };
    paint_label(ctx, info, caption, geom, false, font)
}

/// Paint a group box: a frame with the caption in its top edge. What is inside
/// belongs to its siblings.
pub(super) fn paint_group_box(
    ctx: &mut PaintCtx<'_>,
    info: &ResolvedWindow,
    (hwnd, caption): (u64, &str),
    size: Dimension,
    font: &mut PaintFont<'_>,
) -> Result<()> {
    let line_height = font.resolved.line_height();
    let top = line_height.saturating_div(2);
    let frame = IRect::from_xywh(0, top, size.width, size.height.saturating_sub(top));
    frame_rect(ctx.state, info, frame, COLOR_BTNSHADOW);
    if caption.is_empty() {
        return Ok(());
    }
    let count = caption.chars().count();
    let advance = font
        .engine
        .text_advance(font.resolved, font.key, caption, count);
    let behind = IRect::from_xywh(6, 0, advance.saturating_add(6), line_height);
    fill_client_rect(ctx.state, info, behind, COLOR_BTNFACE);
    let geom = TextGeom {
        tx: info.offset_x.saturating_add(9),
        width: size.width,
        height: line_height,
        color: text_color(ctx.state, hwnd),
    };
    paint_label(ctx, info, caption, geom, false, font)
}

/// Fill a control's face (COLOR_BTNFACE) and draw its 1 px BTNSHADOW border.
pub(super) fn paint_face_and_border(
    state: &mut WinApiState,
    info: &ResolvedWindow,
    size: Dimension,
    pressed: bool,
) {
    let face = if pressed {
        COLOR_BTNFACE_PRESSED
    } else {
        COLOR_BTNFACE
    };
    fill_rect_surface(
        state,
        info.hwnd,
        info.width,
        info.height,
        info.offset_x,
        info.offset_y,
        size.width,
        size.height,
        face,
    );
    stroke_border(state, info, size, COLOR_BTNSHADOW);
}

/// Draw a 1 px border around a control's rect.
pub(super) fn stroke_border(
    state: &mut WinApiState,
    info: &ResolvedWindow,
    size: Dimension,
    color: u32,
) {
    if size.width <= 0 || size.height <= 0 {
        return;
    }
    let (x, y) = (info.offset_x, info.offset_y);
    let right = x.saturating_add(size.width).saturating_sub(1);
    let bottom = y.saturating_add(size.height).saturating_sub(1);
    fill_rect_surface(
        state,
        info.hwnd,
        info.width,
        info.height,
        x,
        y,
        size.width,
        1,
        color,
    );
    fill_rect_surface(
        state,
        info.hwnd,
        info.width,
        info.height,
        x,
        bottom,
        size.width,
        1,
        color,
    );
    fill_rect_surface(
        state,
        info.hwnd,
        info.width,
        info.height,
        x,
        y,
        1,
        size.height,
        color,
    );
    fill_rect_surface(
        state,
        info.hwnd,
        info.width,
        info.height,
        right,
        y,
        1,
        size.height,
        color,
    );
}

/// Re-stroke ONLY the 1 px border edges a partial repaint overpainted — the
/// LISTBOX's row bands span the client's full width and start at its top
/// edge, so a mid-client erase wipes the left/right edges (and the top/bottom
/// only when the band reaches them) but must not re-draw untouched edges:
/// the border fill marks the surface dirty, so an over-eager full re-stroke
/// would widen the published region beyond the true changed band. The edges
/// are clipped to the dirty rect's vertical extent so the re-stroked pixels
/// always land inside the erased area.
pub(super) fn stroke_border_partial(
    state: &mut WinApiState,
    info: &ResolvedWindow,
    size: Dimension,
    dirty: IRect,
    color: u32,
) {
    if size.width <= 0 || size.height <= 0 {
        return;
    }
    let (x, y) = (info.offset_x, info.offset_y);
    let band_top = dirty.top.max(0);
    let band_bottom = dirty.bottom.min(size.height);
    if dirty.top <= 0 {
        fill_rect_surface(
            state,
            info.hwnd,
            info.width,
            info.height,
            x,
            y,
            size.width,
            1,
            color,
        );
    }
    if dirty.bottom >= size.height {
        fill_rect_surface(
            state,
            info.hwnd,
            info.width,
            info.height,
            x,
            y.saturating_add(size.height).saturating_sub(1),
            size.width,
            1,
            color,
        );
    }
    if dirty.left <= 0 && band_bottom > band_top {
        fill_rect_surface(
            state,
            info.hwnd,
            info.width,
            info.height,
            x,
            y.saturating_add(band_top),
            1,
            band_bottom.saturating_sub(band_top),
            color,
        );
    }
    if dirty.right >= size.width && band_bottom > band_top {
        fill_rect_surface(
            state,
            info.hwnd,
            info.width,
            info.height,
            x.saturating_add(size.width).saturating_sub(1),
            y.saturating_add(band_top),
            1,
            band_bottom.saturating_sub(band_top),
            color,
        );
    }
}

/// Remove `&` mnemonic markers from a caption so they are not rendered
/// literally (the underline + Alt activation are deferred). `&&` is the
/// escaped form of a literal ampersand, matching Windows.
#[must_use]
pub(super) fn strip_mnemonics(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut iter = text.chars().peekable();
    while let Some(c) = iter.next() {
        if c == '&' {
            if iter.peek() == Some(&'&') {
                out.push('&');
                iter.next();
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// X origin for a horizontally centered single-line control caption.
pub(super) fn centered_text_x(
    info: &ResolvedWindow,
    width: i32,
    text: &str,
    font_engine: &mut FontEngine,
    resolved: &ResolvedFont,
    key: &FontKey,
) -> i32 {
    let text_w = font_engine.text_advance(resolved, key, text, text.chars().count());
    info.offset_x
        .saturating_add(width.saturating_sub(text_w).saturating_div(2))
}
