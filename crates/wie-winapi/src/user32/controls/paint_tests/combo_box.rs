//! COMBOBOX: painting, and its list and field.

use super::{
    BTNFACE, BTNSHADOW, count_off_fill, frame_pixel, guest_ansi, paint, published, push_control,
    send,
};
use crate::gdi32::IRect;
use crate::user32::wm::WinMsg;

const X: i32 = 10;
const Y: i32 = 10;
const WIDTH: i32 = 120;
const HEIGHT: i32 = 24;

fn combo() -> (crate::WinApiState, u64, u64) {
    let mut state = super::test_state();
    let (top, combo) = push_control(&mut state, "COMBOBOX", (X, Y, WIDTH, HEIGHT), "");
    (state, top, combo)
}

/// An empty COMBOBOX paints the released face inside a `COLOR_BTNSHADOW`
/// border and does not panic. `items.first()` on an empty list is exactly the
/// edge the relocated arm can get wrong.
#[test]
fn an_empty_combo_paints_its_face_without_panicking() {
    let mut engine = super::test_engine();
    let (mut state, top, combo) = combo();
    assert_eq!(
        send(
            &mut engine,
            &mut state,
            combo,
            WinMsg::CB_GETCOUNT.as_u32(),
            0,
            0
        ),
        0,
        "the fixture starts with no items"
    );
    paint(&mut engine, &mut state, combo);
    let frame = published(&mut state, top);

    assert_eq!(
        frame_pixel(&frame, X + 60, Y + 12),
        BTNFACE,
        "the closed combo's interior is COLOR_BTNFACE"
    );
    assert_eq!(
        frame_pixel(&frame, X, Y),
        BTNSHADOW,
        "the combo draws the same 1 px BTNSHADOW border as a button"
    );
    assert_eq!(
        count_off_fill(
            &frame,
            IRect::from_xywh(X + 1, Y + 1, WIDTH - 20, HEIGHT - 2),
            BTNFACE
        ),
        0,
        "an empty combo renders nothing on its face"
    );
}

/// The closed combo shows the selected item, and nothing without a selection.
#[test]
fn the_combo_shows_the_selected_item_not_the_first_one() {
    let mut engine = super::test_engine();
    let (mut state, top, combo) = combo();
    for text in ["a", "bbbbbbbb", "c"] {
        let address = guest_ansi(&mut engine, text);
        send(
            &mut engine,
            &mut state,
            combo,
            WinMsg::CB_ADDSTRING.as_u32(),
            0,
            address,
        );
    }
    paint(&mut engine, &mut state, combo);
    let frame = published(&mut state, top);

    // Without the button at the right.
    let interior = IRect::from_xywh(X + 1, Y + 1, WIDTH - 20, HEIGHT - 2);
    let ink_before = count_off_fill(&frame, interior, BTNFACE);
    assert_eq!(ink_before, 0, "no selection, no caption");

    // Selecting item 1 ("bbbbbbbb") must repaint the caption with *that*
    // item's text.
    send(
        &mut engine,
        &mut state,
        combo,
        WinMsg::CB_SETCURSEL.as_u32(),
        1,
        0,
    );
    paint(&mut engine, &mut state, combo);
    let after = published(&mut state, top);

    assert!(
        count_off_fill(&after, interior, BTNFACE) > ink_before,
        "CB_SETCURSEL must repaint the combo's caption with the selected item"
    );
    // The caption starts at the 4 px left padding.
    let left_half = IRect::from_xywh(X + 1, Y + 1, 40, HEIGHT - 2);
    assert!(count_off_fill(&after, left_half, BTNFACE) > 0);
    // Bottom-right of the face: a left-aligned caption starting at the 4 px
    // padding cannot reach here, at any caption length. (Sampling mid-face at a
    // fixed x is not safe — a long selected item legitimately inks that pixel.)
    assert_eq!(
        frame_pixel(&after, X + WIDTH - 25, Y + HEIGHT - 5),
        BTNFACE,
        "the face is still COLOR_BTNFACE with items present"
    );
}

/// A combo's face survives a repaint after an item append — the `CB_ADDSTRING`
/// arm marks the window and republishes through the same `paint_control` entry
/// point, and a combo whose items list is non-empty must still erase its whole
/// client (it has no row-band scope, so the dirty rect is always the full
/// client).
#[test]
fn adding_an_item_repaints_the_whole_combo_face() {
    let mut engine = super::test_engine();
    let (mut state, top, combo) = combo();
    let first = guest_ansi(&mut engine, "alpha");
    send(
        &mut engine,
        &mut state,
        combo,
        WinMsg::CB_ADDSTRING.as_u32(),
        0,
        first,
    );
    paint(&mut engine, &mut state, combo);
    super::sentinel(&mut state, top, IRect::from_xywh(X, Y, WIDTH, HEIGHT));
    let second = guest_ansi(&mut engine, "beta");
    send(
        &mut engine,
        &mut state,
        combo,
        WinMsg::CB_ADDSTRING.as_u32(),
        0,
        second,
    );
    paint(&mut engine, &mut state, combo);
    let frame = published(&mut state, top);

    // No pixel of the client is left as the sentinel: the combo has no rect
    // scope, so its erase always covers the whole client regardless of what
    // changed. (The pixel VALUES inside the client vary — the border, the face,
    // and anti-aliased glyph ink — so the assertion is about coverage.)
    for y in Y..Y + HEIGHT {
        for x in X..X + WIDTH {
            assert_ne!(
                frame_pixel(&frame, x, y),
                super::SENTINEL,
                "the combo erase must cover every pixel of the client ({x},{y})"
            );
        }
    }
    assert_eq!(
        frame_pixel(&frame, X + 100, Y + 3),
        BTNFACE,
        "the erased face is COLOR_BTNFACE where no glyph ink landed"
    );
}

/// Items of a `CBS_SORT` combo stay sorted with their data; the messages find
/// them, and what is selected shows in the field, which the user can edit.
#[test]
fn an_editable_combo_keeps_its_items_and_its_field_together() {
    const CBS_SORT: u32 = 0x0100;
    const CBS_DROPDOWN: u32 = 0x0002;
    let mut engine = super::test_engine();
    let mut state = super::test_state();
    // The height a program gives is that of the open list.
    let at = (X, Y, WIDTH, 90);
    let style = CBS_SORT | CBS_DROPDOWN;
    let (_top, combo) = super::push_control_with_style(&mut state, "COMBOBOX", style, at, "");
    let mut ask = |state: &mut crate::WinApiState, message: WinMsg, word: u64, text: &str| {
        let address = guest_ansi(&mut engine, text);
        send(&mut engine, state, combo, message.as_u32(), word, address)
    };
    for (at, text) in [(0, "pear"), (0, "Apple"), (1, "fig")] {
        assert_eq!(ask(&mut state, WinMsg::CB_ADDSTRING, 0, text), at);
    }
    let any = u64::MAX;
    assert_eq!(ask(&mut state, WinMsg::CB_FINDSTRING, any, "FI"), 1);
    assert_eq!(ask(&mut state, WinMsg::CB_FINDSTRINGEXACT, any, "FI"), any);
    assert_eq!(ask(&mut state, WinMsg::CB_SELECTSTRING, any, "p"), 2);
    let text = |state: &mut crate::WinApiState, hwnd: u64| {
        let window = crate::user32::find_window(state, hwnd).expect("window");
        (window.control_text.clone(), window.height)
    };
    let (shown, height) = text(&mut state, combo);
    assert_eq!(shown, "pear");
    assert!(height < 40, "a closed combo is one line high, not {height}");

    // Removing an item above it keeps the selection on the same item.
    assert_eq!(ask(&mut state, WinMsg::CB_DELETESTRING, 0, ""), 2);
    assert_eq!(ask(&mut state, WinMsg::CB_GETCURSEL, 0, ""), 1);

    // What is typed in the field is the combo's text.
    let edit = state
        .window_state()
        .windows
        .iter()
        .find(|w| w.parent_handle.as_u64() == combo && w.class_name == "EDIT");
    let edit = edit.expect("the field").handle.as_u64();
    let typed = crate::user32::controls::dispatch_control_proc(
        &mut engine,
        &mut state,
        edit,
        WinMsg::WM_CHAR.as_u32(),
        u64::from(b'x'),
        0,
    );
    drop(typed);
    assert_eq!(
        text(&mut state, combo).0,
        "x",
        "the selected text is replaced"
    );
}
