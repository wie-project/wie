//! COMBOBOX: a text field over a list, as on Windows.
//!
//! The items live in a LISTBOX child, the text of an editable combo in an EDIT
//! child. Of the two, `CBS_SIMPLE` shows the list below the field; the drop-down
//! styles keep it hidden and show its items in a native menu.

use anyhow::Result;

use super::button::paint_face_and_border;
use super::listbox::{find_item, listbox_key_move_selection, listbox_line_height, select_item};
use super::r#static::paint_label;
use super::{
    ControlClassKind, ControlState, Dimension, LBN_DBLCLK, PaintCtx, PaintFont, TextGeom,
    control_items, control_sel_index, control_state, deliver_command, text_color,
};
use crate::gdi32::{ResolvedWindow, fill_rect_surface};
use crate::handles::Hwnd;
use crate::user32::menu::MenuEntry;
use crate::user32::window::window_screen_origin;
use crate::user32::{
    CreateWindowRequest, EN_CHANGE, LBN_SELCHANGE, VK_DOWN, VK_END, VK_HOME, VK_NEXT, VK_PRIOR,
    VK_UP, WM_COMMAND, WS_CHILD, WS_VISIBLE, WinApiState, WinMsg, WindowClassIdentifier,
    create_window_record, find_window, find_window_mut, make_command_wparam,
};

const CBS_TYPEMASK: u32 = 0x0003;
const CBS_SIMPLE: u32 = 0x0001;
const CBS_DROPDOWN: u32 = 0x0002;
const CBS_OWNERDRAW: u32 = 0x0030;
const CBS_SORT: u32 = 0x0100;
const CBS_HASSTRINGS: u32 = 0x0200;
const LBS_SORT: u32 = 0x0002;
const LBS_OWNERDRAW: u32 = 0x0030;
const LBS_HASSTRINGS: u32 = 0x0040;
const ES_AUTOHSCROLL: u32 = 0x0080;
const WS_VSCROLL: u32 = 0x0020_0000;

const CBN_SELCHANGE: u64 = 1;
const CBN_DBLCLK: u64 = 2;
const CBN_EDITCHANGE: u64 = 5;
const CBN_SELENDOK: u64 = 9;

const VK_F4: u64 = 0x73;

/// Width of the drop-down button.
const BUTTON_WIDTH: i32 = 17;
/// Height of the field around its line of text.
const FIELD_PADDING: i32 = 8;

/// The messages that only name the list differently: `(CB_*, LB_*)`.
const LIST_MESSAGES: [(WinMsg, WinMsg); 20] = [
    (WinMsg::CB_ADDSTRING, WinMsg::LB_ADDSTRING),
    (WinMsg::CB_DELETESTRING, WinMsg::LB_DELETESTRING),
    (WinMsg::CB_GETCOUNT, WinMsg::LB_GETCOUNT),
    (WinMsg::CB_GETCURSEL, WinMsg::LB_GETCURSEL),
    (WinMsg::CB_GETLBTEXT, WinMsg::LB_GETTEXT),
    (WinMsg::CB_GETLBTEXTLEN, WinMsg::LB_GETTEXTLEN),
    (WinMsg::CB_INSERTSTRING, WinMsg::LB_INSERTSTRING),
    (WinMsg::CB_RESETCONTENT, WinMsg::LB_RESETCONTENT),
    (WinMsg::CB_FINDSTRING, WinMsg::LB_FINDSTRING),
    (WinMsg::CB_SELECTSTRING, WinMsg::LB_SELECTSTRING),
    (WinMsg::CB_SETCURSEL, WinMsg::LB_SETCURSEL),
    (WinMsg::CB_GETITEMDATA, WinMsg::LB_GETITEMDATA),
    (WinMsg::CB_SETITEMDATA, WinMsg::LB_SETITEMDATA),
    (WinMsg::CB_SETITEMHEIGHT, WinMsg::LB_SETITEMHEIGHT),
    (WinMsg::CB_GETITEMHEIGHT, WinMsg::LB_GETITEMHEIGHT),
    (WinMsg::CB_FINDSTRINGEXACT, WinMsg::LB_FINDSTRINGEXACT),
    (WinMsg::CB_GETTOPINDEX, WinMsg::LB_GETTOPINDEX),
    (WinMsg::CB_SETTOPINDEX, WinMsg::LB_SETTOPINDEX),
    (WinMsg::CB_INITSTORAGE, WinMsg::LB_INITSTORAGE),
    (WinMsg::WM_MOUSEWHEEL, WinMsg::WM_MOUSEWHEEL),
];

/// The children of a combo box; `edit` is 0 when its text cannot be typed.
fn parts(state: &WinApiState, hwnd: u64) -> Option<(u64, u64)> {
    match control_state(state, hwnd) {
        Some(ControlState::ComboBox { edit, list }) if *list != 0 => Some((*edit, *list)),
        _ => None,
    }
}

/// Handles `USER32.dll!GetComboBoxInfo(HWND, PCOMBOBOXINFO)`: `DWORD cbSize`,
/// the field's and the button's `RECT`s, `DWORD stateButton` @36, and the handles
/// of the box @40, its field @48 and its list @56.
pub(crate) fn handle_get_combo_box_info(
    ctx: &mut crate::HandlerContext<'_>,
) -> Result<crate::WinApiHandlerResult> {
    let hwnd = crate::win64_args::arg(ctx.engine, 0)?;
    let info = crate::win64_args::arg(ctx.engine, 1)?;
    let size = find_window(ctx.state, hwnd).map(|window| (window.width, window.height));
    let (Some((edit, list)), Some((width, height))) = (parts(ctx.state, hwnd), size) else {
        return ctx.finish(0);
    };
    if info == 0 {
        return ctx.finish(0);
    }
    let button = width.saturating_sub(BUTTON_WIDTH);
    let rects = [0, 0, button, height, button, 0, width, height, 0];
    let handles = [hwnd, edit, list].map(u64::to_le_bytes).concat();
    let bytes = [rects.map(i32::to_le_bytes).concat(), handles].concat();
    ctx.engine.mem_write(info.wrapping_add(4), &bytes)?;
    ctx.finish(1)
}

/// The combo box whose field `hwnd` is.
pub(super) fn field_owner(state: &mut WinApiState, hwnd: u64) -> Option<u64> {
    let parent = find_window(state, hwnd)?.parent_handle.as_u64();
    parts(state, parent)
        .is_some_and(|(edit, _)| edit == hwnd)
        .then_some(parent)
}

/// Give the new combo box `hwnd` its list and, when it is editable, its field.
pub(crate) fn create_parts(state: &mut WinApiState, hwnd: u64, unicode: bool) -> Result<()> {
    let Some((style, text)) = find_window(state, hwnd).map(|w| (w.style, w.control_text.clone()))
    else {
        return Ok(());
    };
    let mut part = |class: &str, style: u32, title: String| -> Result<u64> {
        let request = CreateWindowRequest {
            class_identifier: WindowClassIdentifier::Name(class.to_owned()),
            title,
            style: style | WS_CHILD,
            extended_style: 0,
            parent_handle: hwnd,
            // The id Windows gives both.
            menu_handle: if class == "EDIT" { 1001 } else { 1000 },
            instance_handle: 0,
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        };
        Ok(create_window_record(state, request, unicode)?.0)
    };
    let kind = style & CBS_TYPEMASK;
    let mut list_style = WS_VSCROLL | (style & CBS_OWNERDRAW) & LBS_OWNERDRAW;
    for (from, to) in [(CBS_SORT, LBS_SORT), (CBS_HASSTRINGS, LBS_HASSTRINGS)] {
        if style & from != 0 {
            list_style |= to;
        }
    }
    if kind == CBS_SIMPLE {
        list_style |= WS_VISIBLE;
    }
    let edit = if matches!(kind, CBS_SIMPLE | CBS_DROPDOWN) {
        part("EDIT", WS_VISIBLE | ES_AUTOHSCROLL, text)?
    } else {
        0
    };
    let list = part("LISTBOX", list_style, String::new())?;
    let handle = Hwnd::from(hwnd);
    let combo = ControlState::ComboBox { edit, list };
    drop(state.window_state().control_states.insert(handle, combo));
    layout(state, hwnd);
    Ok(())
}

/// Place the parts of a combo box after it was sized or got a font. A drop-down
/// one is as high as its field: the height a program asks for is the list's.
pub(crate) fn layout(state: &mut WinApiState, hwnd: u64) {
    let Some((edit, list)) = parts(state, hwnd) else {
        return;
    };
    let field = listbox_line_height(state, hwnd).saturating_add(FIELD_PADDING);
    let Some(window) = find_window_mut(state, hwnd) else {
        return;
    };
    let simple = window.style & CBS_TYPEMASK == CBS_SIMPLE;
    if !simple && !(1..=field).contains(&window.height) {
        window.height = field;
        window.client_rect.3 = field;
    }
    let (width, height) = (window.width, window.height);
    let edit_width = if simple {
        width
    } else {
        width.saturating_sub(BUTTON_WIDTH)
    };
    let below = height.saturating_sub(field).max(0);
    for (part, y, width, height) in [
        (edit, 0, edit_width, field.min(height)),
        (list, field, width, below),
    ] {
        if let Some(window) = find_window_mut(state, part) {
            window.y = y;
            window.width = width.max(0);
            window.height = height;
            window.client_rect = (0, 0, width.max(0), height);
            window.invalidate();
        }
        super::edit_reset_invalid_rows(state, part);
    }
    state.window_state().touch_window_mirror();
}

/// Show `text` in the field of a combo box.
fn set_field_text(state: &mut WinApiState, hwnd: u64, text: &str) {
    let edit = parts(state, hwnd).map_or(0, |(edit, _)| edit);
    for part in [hwnd, edit] {
        if let Some(window) = find_window_mut(state, part) {
            text.clone_into(&mut window.control_text);
        }
    }
    if edit != 0 {
        super::edit_clear_undo_buffer(state, edit);
        super::edit_set_selection(state, edit, 0, -1);
        super::edit_reset_invalid_rows(state, edit);
        super::invalidate_and_request_paint(state, edit);
    }
    super::invalidate_and_request_paint(state, hwnd);
}

/// The text of the combo box `hwnd` was set from outside: its field follows.
pub(crate) fn text_was_set(state: &mut WinApiState, hwnd: u64) {
    if parts(state, hwnd).is_some_and(|(edit, _)| edit != 0) {
        let text = find_window(state, hwnd).map_or_else(String::new, |w| w.control_text.clone());
        set_field_text(state, hwnd, &text);
    }
}

/// Show the selected item in the field; nothing when none is.
fn show_selected(state: &mut WinApiState, hwnd: u64) {
    let selected = usize::try_from(control_sel_index(state, hwnd)).ok();
    let text = selected
        .and_then(|index| control_items(state, hwnd).get(index).cloned())
        .unwrap_or_default();
    set_field_text(state, hwnd, &text);
}

/// The user chose another item: show it and tell the parent.
fn notify_selection(state: &mut WinApiState, hwnd: u64) -> Result<Option<u64>> {
    show_selected(state, hwnd);
    let Some((id, parent)) = find_window(state, hwnd).map(|w| (w.menu_handle, w.parent_handle))
    else {
        return Ok(Some(0));
    };
    // Windows sends both, in this order. One call can only run the first.
    let changed = make_command_wparam(id, CBN_SELCHANGE);
    state.post_message(parent, WM_COMMAND, changed, hwnd)?;
    deliver_command(state, hwnd, make_command_wparam(id, CBN_SELENDOK))
}

/// `WM_COMMAND` from a part of the combo box `hwnd`, passed on in its name.
/// `None` when `hwnd` is no combo box.
pub(super) fn part_command(
    state: &mut WinApiState,
    hwnd: u64,
    child: u64,
    word_parameter: u64,
) -> Option<Result<Option<u64>>> {
    let (edit, list) = parts(state, hwnd)?;
    let id = find_window(state, hwnd).map_or(0, |w| w.menu_handle);
    let notification = (word_parameter >> 16) & 0xFFFF;
    Some(match notification {
        LBN_SELCHANGE if child == list => notify_selection(state, hwnd),
        LBN_DBLCLK if child == list => {
            deliver_command(state, hwnd, make_command_wparam(id, CBN_DBLCLK))
        }
        EN_CHANGE if child == edit => {
            let text =
                find_window(state, edit).map_or_else(String::new, |w| w.control_text.clone());
            if let Some(window) = find_window_mut(state, hwnd) {
                window.control_text = text;
            }
            deliver_command(state, hwnd, make_command_wparam(id, CBN_EDITCHANGE))
        }
        _ => Ok(Some(0)),
    })
}

/// Let the user pick from the items of a drop-down combo box.
///
/// shortcut: the parent is not told with `CBN_DROPDOWN` first; send it when a
/// program turns up that fills its list only then.
fn drop_down(state: &mut WinApiState, hwnd: u64, list: u64) -> Result<Option<u64>> {
    let (width, height) = find_window(state, hwnd).map_or((0, 0), |w| (w.width, w.height));
    if width == 0 {
        return Ok(Some(0));
    }
    let picked = crate::user32::popup_menu::pick(state, hwnd, (0, height), |state| {
        let selected = usize::try_from(control_sel_index(state, hwnd)).ok();
        let items = control_items(state, hwnd).iter().enumerate();
        items
            .map(|(index, text)| MenuEntry::Item {
                id: u32::try_from(index).map_or(0, |index| index.saturating_add(1)),
                // An ampersand in a menu marks a shortcut key.
                text: text.replace('&', "&&"),
                enabled: true,
                checked: Some(index) == selected,
            })
            .collect()
    })?;
    let index = picked.and_then(|id| i32::try_from(id).ok());
    match index.map(|id| id.saturating_sub(1)) {
        Some(index) if select_item(state, list, index) => notify_selection(state, hwnd),
        _ => Ok(Some(0)),
    }
}

/// The messages a combo box handles before the arms all controls share.
pub(super) fn dispatch_combo_message(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    hwnd: u64,
    message: u32,
    word_parameter: u64,
    long_parameter: u64,
) -> Result<Option<u64>> {
    let Some((edit, list)) = parts(state, hwnd) else {
        return Ok(None);
    };
    let simple = find_window(state, hwnd).is_some_and(|w| w.style & CBS_TYPEMASK == CBS_SIMPLE);
    let message = WinMsg::from(message);
    let mut to_edit = |state: &mut WinApiState, message: WinMsg, word, long| {
        if edit == 0 {
            return Ok(Some(u64::MAX)); // CB_ERR
        }
        ControlClassKind::Edit.dispatch(engine, state, edit, message.as_u32(), word, long)
    };
    match message {
        WinMsg::CB_LIMITTEXT => to_edit(state, WinMsg::EM_LIMITTEXT, word_parameter, 0),
        WinMsg::CB_GETEDITSEL => to_edit(state, WinMsg::EM_GETSEL, word_parameter, long_parameter),
        WinMsg::CB_SETEDITSEL => {
            // Both ends in one parameter; -1 is "the end" in either.
            let end = |at: u64| match at & 0xFFFF {
                0xFFFF => u64::MAX,
                at => at,
            };
            let (from, to) = (end(long_parameter), end(long_parameter >> 16));
            to_edit(state, WinMsg::EM_SETSEL, from, to)
        }
        WinMsg::WM_CUT | WinMsg::WM_COPY | WinMsg::WM_PASTE | WinMsg::WM_CLEAR => {
            to_edit(state, message, word_parameter, long_parameter)
        }
        WinMsg::CB_GETDROPPEDSTATE | WinMsg::CB_GETEXTENDEDUI | WinMsg::CB_SETEXTENDEDUI => {
            Ok(Some(0))
        }
        // The menu is only ever opened by the user.
        WinMsg::CB_SHOWDROPDOWN => Ok(Some(1)),
        WinMsg::CB_GETDROPPEDWIDTH | WinMsg::CB_SETDROPPEDWIDTH => {
            let width = find_window(state, hwnd).map_or(0, |w| w.width);
            Ok(Some(u64::try_from(width).unwrap_or(0)))
        }
        WinMsg::CB_GETDROPPEDCONTROLRECT => {
            let (x, y) = window_screen_origin(state, hwnd).unwrap_or((0, 0));
            let size = find_window(state, hwnd).map_or((0, 0), |w| (w.width, w.height));
            let rect = [x, y, x.saturating_add(size.0), y.saturating_add(size.1)];
            engine.mem_write(long_parameter, &rect.map(i32::to_le_bytes).concat())?;
            Ok(Some(1))
        }
        WinMsg::WM_SETFONT => {
            for part in [edit, list] {
                crate::user32::window::set_window_font(state, part, word_parameter, long_parameter);
            }
            crate::user32::window::set_window_font(state, hwnd, word_parameter, long_parameter);
            layout(state, hwnd);
            Ok(Some(0))
        }
        // The focus belongs to the field.
        WinMsg::WM_SETFOCUS if edit != 0 => {
            state.window_state().focus_window_handle = Hwnd::from(edit);
            state.window_state().touch_window_mirror();
            to_edit(state, WinMsg::WM_SETFOCUS, word_parameter, long_parameter)
        }
        WinMsg::WM_LBUTTONDOWN | WinMsg::WM_LBUTTONDBLCLK if !simple => {
            let focus = if edit == 0 { hwnd } else { edit };
            state.window_state().focus_window_handle = Hwnd::from(focus);
            state.window_state().touch_window_mirror();
            drop_down(state, hwnd, list)
        }
        WinMsg::WM_KEYDOWN => match word_parameter & 0xFF {
            vk @ (VK_UP | VK_DOWN | VK_HOME | VK_END | VK_PRIOR | VK_NEXT) => {
                if listbox_key_move_selection(state, list, vk) {
                    return notify_selection(state, hwnd);
                }
                Ok(Some(0))
            }
            VK_F4 if !simple => drop_down(state, hwnd, list),
            _ => Ok(None),
        },
        // A letter goes to the next item that starts with it.
        WinMsg::WM_CHAR if edit == 0 => {
            let from = control_sel_index(state, hwnd);
            let typed = u32::try_from(word_parameter).ok().and_then(char::from_u32);
            let found = typed.and_then(|typed| {
                find_item(control_items(state, hwnd), from, &typed.to_string(), false)
            });
            match found.and_then(|index| i32::try_from(index).ok()) {
                Some(index) if select_item(state, list, index) => notify_selection(state, hwnd),
                _ => Ok(Some(0)),
            }
        }
        WinMsg::WM_MOUSEWHEEL if !simple => Ok(None),
        _ => {
            let Some((_, to_list)) = LIST_MESSAGES.iter().find(|(from, _)| *from == message) else {
                return Ok(None);
            };
            let result = ControlClassKind::ListBox.dispatch(
                engine,
                state,
                list,
                to_list.as_u32(),
                word_parameter,
                long_parameter,
            )?;
            if matches!(
                message,
                WinMsg::CB_SETCURSEL | WinMsg::CB_SELECTSTRING | WinMsg::CB_RESETCONTENT
            ) {
                show_selected(state, hwnd);
            }
            Ok(result)
        }
    }
}

/// Paint what the parts of a combo box leave free: the closed field of a
/// drop-down list, and the button of either drop-down style.
pub(super) fn paint_combo(
    ctx: &mut PaintCtx<'_>,
    info: &ResolvedWindow,
    (hwnd, text): (u64, &str),
    size: Dimension,
    font: &mut PaintFont<'_>,
) -> Result<()> {
    let edit = parts(ctx.state, hwnd).map_or(0, |(edit, _)| edit);
    if find_window(ctx.state, hwnd).is_some_and(|w| w.style & CBS_TYPEMASK == CBS_SIMPLE) {
        return Ok(());
    }
    let button_x = size.width.saturating_sub(BUTTON_WIDTH);
    if edit == 0 {
        paint_face_and_border(ctx.state, info, size, false);
        let geom = TextGeom {
            tx: info.offset_x.saturating_add(4),
            width: button_x,
            height: size.height,
            color: text_color(ctx.state, hwnd),
        };
        paint_label(ctx, info, text, geom, false, font)?;
    } else {
        let mut button = *info;
        button.offset_x = button.offset_x.saturating_add(button_x);
        let size = Dimension::new(BUTTON_WIDTH, size.height);
        paint_face_and_border(ctx.state, &button, size, false);
    }
    // The arrow, a row at a time.
    let color = text_color(ctx.state, hwnd);
    let x = info.offset_x.saturating_add(button_x).saturating_add(5);
    let y = info
        .offset_y
        .saturating_add(size.height.saturating_div(2))
        .saturating_sub(2);
    for row in 0..4_i32 {
        let width = 7_i32.saturating_sub(row.saturating_mul(2));
        fill_rect_surface(
            ctx.state,
            info.hwnd,
            info.width,
            info.height,
            x.saturating_add(row),
            y.saturating_add(row),
            width,
            1,
            color,
        );
    }
    Ok(())
}
