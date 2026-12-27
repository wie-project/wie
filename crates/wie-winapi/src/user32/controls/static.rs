//! STATIC-class painting: labels, rectangles and frames (split from `controls.rs`).

use anyhow::Result;

use super::button::{frame_rect, strip_mnemonics};
use super::listbox::render_control_text;
use super::paint::{invalidate_and_request_paint, label_reset_invalid_full};
use super::{
    COLOR_BTNFACE, COLOR_BTNHIGHLIGHT, COLOR_BTNSHADOW, ControlState, Dimension, PaintCtx,
    PaintFont, TextGeom, control_state, control_state_mut, text_color,
};
use crate::WinApiState;
use crate::gdi32::{IRect, ResolvedWindow};
use crate::user32::find_window;
use crate::user32::icon_draw::draw_on_window;

const SS_TYPEMASK: u32 = 0x001F;
const SS_CENTER: u32 = 0x0001;
const SS_RIGHT: u32 = 0x0002;
const SS_NOPREFIX: u32 = 0x0080;
const SS_CENTERIMAGE: u32 = 0x0200;
/// Left inset of a label's text.
const INSET: i32 = 2;

/// Whether a label's text is one line at its left edge, whatever the text is:
/// such a label repaints only the text that changed.
pub(super) fn is_one_line(style: u32, height: i32, line_height: i32) -> bool {
    let wraps = style & SS_TYPEMASK <= SS_RIGHT && height >= line_height.saturating_mul(2);
    !wraps && !matches!(style & SS_TYPEMASK, SS_CENTER | SS_RIGHT)
}

/// Break `text` into the lines of a label `width` wide, between words.
fn wrap(text: &str, width: i32, mut measure: impl FnMut(&str) -> i32) -> Vec<String> {
    let mut lines = Vec::new();
    for paragraph in text.split('\n') {
        let mut line = String::new();
        for word in paragraph.trim_end_matches('\r').split(' ') {
            let longer = if line.is_empty() {
                word.to_owned()
            } else {
                format!("{line} {word}")
            };
            if !line.is_empty() && measure(&longer) > width {
                lines.push(std::mem::replace(&mut line, word.to_owned()));
            } else {
                line = longer;
            }
        }
        lines.push(line);
    }
    lines
}

/// Answer the messages that give an `SS_ICON` label its picture; `None` for any
/// other message.
///
/// shortcut: the icon named by a dialog template's label is not loaded; do it
/// when a dialog shows a gap where one belongs.
pub(super) fn dispatch_icon_message(
    state: &mut WinApiState,
    hwnd: u64,
    (message, word_parameter, long_parameter): (u32, u64, u64),
) -> Option<u64> {
    const STM_SETICON: u32 = 0x0170;
    const STM_GETICON: u32 = 0x0171;
    const STM_SETIMAGE: u32 = 0x0172;
    const STM_GETIMAGE: u32 = 0x0173;
    const IMAGE_ICON: u64 = 1;
    let new = match message {
        STM_SETICON => Some(word_parameter),
        STM_SETIMAGE if word_parameter == IMAGE_ICON => Some(long_parameter),
        STM_GETICON => None,
        STM_GETIMAGE if word_parameter == IMAGE_ICON => None,
        _ => return None,
    };
    let ControlState::Static { icon, .. } = control_state_mut(state, hwnd) else {
        return None;
    };
    let old = *icon;
    if let Some(new) = new {
        *icon = new;
        label_reset_invalid_full(state, hwnd);
        invalidate_and_request_paint(state, hwnd);
    }
    Some(old)
}

/// Paint the static control `hwnd` over its erased client area, as its `SS_*`
/// type says. Bitmaps are left blank.
pub(super) fn paint_static(
    ctx: &mut PaintCtx<'_>,
    info: &ResolvedWindow,
    (hwnd, text): (u64, &str),
    size: Dimension,
    font: &mut PaintFont<'_>,
) -> Result<()> {
    const BLACK: u32 = 0;
    let style = find_window(ctx.state, hwnd).map_or(0, |w| w.style);
    let whole = IRect::from_xywh(0, 0, size.width, size.height);
    let kind = style & SS_TYPEMASK;
    match kind {
        // SS_BLACKRECT, SS_GRAYRECT, SS_WHITERECT
        4..=6 => {
            let color = [BLACK, COLOR_BTNSHADOW, COLOR_BTNHIGHLIGHT];
            let color = color
                .get(kind as usize - 4)
                .copied()
                .unwrap_or(COLOR_BTNFACE);
            super::paint::fill_client_rect(ctx.state, info, whole, color);
            return Ok(());
        }
        // SS_BLACKFRAME, SS_GRAYFRAME, SS_WHITEFRAME
        7..=9 => {
            let color = [BLACK, COLOR_BTNSHADOW, COLOR_BTNHIGHLIGHT];
            let color = color
                .get(kind as usize - 7)
                .copied()
                .unwrap_or(COLOR_BTNFACE);
            frame_rect(ctx.state, info, whole, color);
            return Ok(());
        }
        // SS_ETCHEDHORZ, SS_ETCHEDVERT, SS_ETCHEDFRAME
        0x10 => {
            let line = IRect::from_xywh(0, 0, size.width, 1);
            super::paint::fill_client_rect(ctx.state, info, line, COLOR_BTNSHADOW);
            return Ok(());
        }
        0x11 => {
            let line = IRect::from_xywh(0, 0, 1, size.height);
            super::paint::fill_client_rect(ctx.state, info, line, COLOR_BTNSHADOW);
            return Ok(());
        }
        0x12 => {
            frame_rect(ctx.state, info, whole, COLOR_BTNSHADOW);
            return Ok(());
        }
        // SS_ICON
        3 => {
            if let Some(&ControlState::Static { icon, .. }) = control_state(ctx.state, hwnd) {
                draw_on_window(ctx.state, info, icon, (0, 0), (0, 0));
            }
            return Ok(());
        }
        // SS_LEFT, SS_CENTER, SS_RIGHT, SS_SIMPLE, SS_LEFTNOWORDWRAP
        0..=2 | 0x0B | 0x0C => {}
        _ => return Ok(()),
    }
    let caption = if style & SS_NOPREFIX == 0 {
        strip_mnemonics(text)
    } else {
        text.to_owned()
    };
    let line_height = font.resolved.line_height();
    let one_line = size.height < line_height.saturating_mul(2) || kind > SS_RIGHT;
    let mut measure = |line: &str| {
        let count = line.chars().count();
        font.engine
            .text_advance(font.resolved, font.key, line, count)
    };
    let room = size.width.saturating_sub(INSET);
    let lines: Vec<(String, i32)> = if one_line {
        vec![caption]
    } else {
        wrap(&caption, room, &mut measure)
    }
    .into_iter()
    .map(|line| {
        let left = match kind {
            SS_CENTER => size.width.saturating_sub(measure(&line)).saturating_div(2),
            SS_RIGHT => room.saturating_sub(measure(&line)),
            _ => INSET,
        };
        (line, left)
    })
    .collect();
    let color = text_color(ctx.state, hwnd);
    let single = lines.len() == 1 && (one_line || style & SS_CENTERIMAGE != 0);
    for (row, (line, left)) in (0_i32..).zip(lines) {
        let mut at = *info;
        // `paint_label` centers a line in the height it is given.
        let height = if single { size.height } else { line_height };
        at.offset_y = at.offset_y.saturating_add(row.saturating_mul(line_height));
        if at.offset_y.saturating_sub(info.offset_y) >= size.height {
            break;
        }
        let geom = TextGeom {
            tx: info.offset_x.saturating_add(left),
            width: size.width,
            height,
            color,
        };
        paint_label(ctx, &at, &line, geom, false, font)?;
    }
    Ok(())
}

/// Draw a single line of control text, vertically centered, black on the
/// control's face. `geom.tx` is the caller-computed left edge (centered or
/// padded); the glyphs are clipped to the control's rect.
pub(super) fn paint_label(
    ctx: &mut PaintCtx<'_>,
    info: &ResolvedWindow,
    text: &str,
    geom: TextGeom,
    pressed: bool,
    font: &mut PaintFont<'_>,
) -> Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    let line_h = font.resolved.line_height();
    let ty = info
        .offset_y
        .saturating_add(geom.height.saturating_sub(line_h).saturating_div(2))
        .max(info.offset_y);
    // Pressed buttons offset their caption one pixel down/right (classic 3D).
    let (tx, ty) = if pressed {
        (geom.tx.saturating_add(1), ty.saturating_add(1))
    } else {
        (geom.tx, ty)
    };
    let right = info.offset_x.saturating_add(geom.width);
    let bottom = info.offset_y.saturating_add(geom.height);
    render_control_text(
        ctx,
        info.hwnd,
        IRect::from_xywh(
            tx,
            ty,
            i32::try_from(info.width).unwrap_or(0),
            i32::try_from(info.height).unwrap_or(0),
        ),
        text,
        geom.color,
        Some(IRect {
            left: info.offset_x,
            top: info.offset_y,
            right,
            bottom,
        }),
        font,
    )
}

#[cfg(test)]
mod tests {
    use super::wrap;

    /// Lines break between words and at line ends; a word too long stays whole.
    #[test]
    fn labels_wrap_between_words() {
        let lines = |text| wrap(text, 9, |line| i32::try_from(line.len()).unwrap_or(0));
        assert_eq!(lines("one two three"), ["one two", "three"]);
        assert_eq!(lines("one\r\n\ntwo"), ["one", "", "two"]);
        assert_eq!(lines("incomprehensible a"), ["incomprehensible", "a"]);
        assert_eq!(lines(""), [""]);
    }
}
