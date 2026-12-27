//! Dialog rendering: the dialog window's face + border.

use crate::capability::PresentAccess;
use crate::gdi32::IRect;
use crate::gdi32::fill_rect_surface;
use crate::gdi32::resolve_window_ancestor;
use crate::gdi32::subtract_rect;
use crate::user32::controls::{clip_rects_around_above, is_group_box, repaint_group_boxes};
use crate::user32::{FrameStyle, WS_CAPTION, WinApiState, find_window};

/// `GetSysColor(COLOR_BTNFACE)` — the classic dialog face color.
const DIALOG_BG: u32 = 0x00F0_F0F0;
/// `GetSysColor(COLOR_BTNSHADOW)` — the dialog border gray.
const DIALOG_BORDER: u32 = 0x00A0_A0A0;
/// A dialog with a border, whatever its other styles.
const DS_MODALFRAME: u32 = 0x80;

/// Paint a dialog window's face, and its border unless the host window has one.
///
/// The face honors the dialog's forced `WS_CLIPCHILDREN` (subtract_rect
/// decomposition, mirroring `blit.rs`), so a dialog repaint can never erase
/// its controls. The face also decomposes around the windows that composite
/// ABOVE the dialog in the same surface (a later dialog over this one), so
/// the face fill cannot overwrite a window on top of it. Publishes the owner
/// surface so headless frame capture sees the dialog the moment it opens;
/// control paints publish afterwards.
pub(crate) fn paint_dialog(state: &mut WinApiState, hwnd: u64) {
    let (width, height) = find_window(state, hwnd).map_or((0, 0), |w| (w.width, w.height));
    if width <= 0 || height <= 0 {
        return;
    }
    let Some(info) = resolve_window_ancestor(state, hwnd) else {
        return;
    };
    // WS_CLIPCHILDREN: decompose the face rect around every visible child so
    // the face fill cannot cover a control that painted first.
    let children: Vec<IRect> = state
        .window_state()
        .windows
        .iter()
        .filter(|w| {
            w.parent_handle == crate::handles::Hwnd::from(hwnd) && w.visible && !is_group_box(w)
        })
        .map(|w| IRect::from_xywh(w.x, w.y, w.width, w.height))
        .collect();
    let mut rects = vec![IRect {
        left: 0,
        top: 0,
        right: width,
        bottom: height,
    }];
    for child in children {
        rects = subtract_rect(rects, child);
    }
    // Offset the dialog-local face rects into surface coordinates, then
    // decompose around the windows that composite above the dialog (the
    // z-order-aware update-region clip).
    let surface_rects: Vec<IRect> = rects
        .iter()
        .map(|rect| IRect {
            left: rect.left.saturating_add(info.offset_x),
            top: rect.top.saturating_add(info.offset_y),
            right: rect.right.saturating_add(info.offset_x),
            bottom: rect.bottom.saturating_add(info.offset_y),
        })
        .collect();
    let face_rects = clip_rects_around_above(
        state,
        info.hwnd.as_u64(),
        info.dc_window.as_u64(),
        surface_rects,
    );
    for rect in face_rects {
        if rect.width() <= 0 || rect.height() <= 0 {
            continue;
        }
        fill_rect_surface(
            state,
            info.hwnd,
            info.width,
            info.height,
            rect.left,
            rect.top,
            rect.width(),
            rect.height(),
            DIALOG_BG,
        );
    }
    // 1 px border around the dialog (classic 3D shadow gray).
    let bordered = find_window(state, hwnd).is_some_and(|w| {
        let own_window = w.parent_handle == crate::handles::Hwnd::NULL;
        w.style & (WS_CAPTION | DS_MODALFRAME) != 0
            && !(own_window && FrameStyle::from_guest_style(w.style).decorated)
    });
    if bordered && width > 2 && height > 2 {
        let right = info.offset_x.saturating_add(width).saturating_sub(1);
        let bottom = info.offset_y.saturating_add(height).saturating_sub(1);
        let border_rects = clip_rects_around_above(
            state,
            info.hwnd.as_u64(),
            info.dc_window.as_u64(),
            [
                IRect::from_xywh(info.offset_x, info.offset_y, width, 1),
                IRect::from_xywh(info.offset_x, bottom, width, 1),
                IRect::from_xywh(info.offset_x, info.offset_y, 1, height),
                IRect::from_xywh(right, info.offset_y, 1, height),
            ]
            .to_vec(),
        );
        for rect in border_rects {
            if rect.width() <= 0 || rect.height() <= 0 {
                continue;
            }
            fill_rect_surface(
                state,
                info.hwnd,
                info.width,
                info.height,
                rect.left,
                rect.top,
                rect.width(),
                rect.height(),
                DIALOG_BORDER,
            );
        }
    }
    repaint_group_boxes(state, hwnd);
    // One publish for the whole face + border (per-piece publishes would fire
    // the wake callback once per decomposed rect). B3.6: deferred — the
    // runtime drains pending publishes once per repaint cycle, so the
    // dialog face and the control paints that follow it emit one frame.
    state.publish_deferred(info.hwnd);
}
