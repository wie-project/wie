//! Small window, menu and text calls, one row and a few lines each.

use anyhow::{Context, Result};

use super::{find_window, scroll, stubs, window};
use crate::gdi32::canvas::{self, Image, Source};
use crate::guest_memory::{read_i32, read_u32, write_i32, write_u32, write_u64};
use crate::handles::Hwnd;
use crate::state::WindowFlags;
use crate::vfs::{CP_OEMCP, multibyte_to_wide, wide_to_multibyte};
use crate::win64_args::arg;
use crate::{HandlerContext, WinApiHandlerResult};

type Answer = Result<WinApiHandlerResult>;

crate::soft_dispatch::soft_exports! {
    ("calculatepopupwindowposition", calculate_popup_window_position),
    ("chartooema", copy_ansi::<false>),
    ("chartooembuffa", copy_ansi::<true>),
    ("chartooembuffw", wide_to_oem::<true>),
    ("chartooemw", wide_to_oem::<false>),
    ("childwindowfrompoint", child_window_from_point),
    ("copyrect", copy_rect),
    ("createsyntheticpointerdevice", refuse),
    ("destroysyntheticpointerdevice", refuse),
    ("dragdetect", refuse),
    ("drawstatew", draw_state_w),
    ("enablescrollbar", stubs::handle_accept_true),
    ("exitwindowsex", no_privilege),
    ("getcomboboxinfo", super::controls::combobox::handle_get_combo_box_info),
    ("getguithreadinfo", get_gui_thread_info),
    ("getkeynametextw", super::input::handle_get_key_name_text_w),
    ("getlastactivepopup", get_last_active_popup),
    ("getmenuitemid", super::menu::handle_get_menu_item_id),
    ("getnextdlggroupitem", super::dialog::handle_get_next_dlg_group_item),
    ("getnextdlgtabitem", super::dialog::handle_get_next_dlg_tab_item),
    ("getpriorityclipboardformat", get_priority_clipboard_format),
    ("getscrollbarinfo", scroll::get_scroll_bar_info),
    ("getscrollinfo", scroll::get_scroll_info),
    ("getscrollpos", scroll::get_scroll_pos),
    ("getscrollrange", scroll::get_scroll_range),
    ("gettopwindow", get_top_window),
    ("getupdatergn", get_update_rgn),
    ("hilitemenuitem", stubs::handle_accept_true),
    ("injectsyntheticpointerinput", refuse),
    ("insertmenua", super::menu::handle_insert_menu::<false>),
    ("insertmenuw", super::menu::handle_insert_menu::<true>),
    ("internalgetwindowtext", window::handle_get_window_text_w),
    ("ischaralphanumericw", is_char_alpha_numeric_w),
    ("ischarlowerw", is_char_lower_w),
    ("isguithread", stubs::handle_accept_true),
    ("iswineventhookinstalled", refuse),
    ("killsystemtimer", super::handle_kill_timer),
    ("loadbitmapa", load_bitmap),
    ("loadbitmapw", load_bitmap),
    ("loadcursorfromfilea", refuse),
    ("loadcursorfromfilew", refuse),
    ("lockwindowupdate", stubs::handle_accept_true),
    ("lockworkstation", no_privilege),
    ("mapdialogrect", map_dialog_rect),
    ("mouse_event", refuse),
    ("oemtochara", copy_ansi::<false>),
    ("oemtocharbuffa", copy_ansi::<true>),
    ("oemtocharbuffw", oem_to_wide::<true>),
    ("oemtocharw", oem_to_wide::<false>),
    ("opendesktopw", stubs::handle_open_input_desktop),
    ("openwindowstationw", refuse),
    ("privateextracticonexw", super::extract_icons::private_extract_icon_ex),
    ("privateextracticonsw", super::extract_icons::private_extract_icons),
    ("registerclipboardformata", crate::clipboard::handle_register_clipboard_format_a),
    ("scrollwindow", scroll_window),
    ("sendnotifymessagea", super::message::handle_send_message_a),
    ("sendnotifymessagew", super::message::handle_send_message_w),
    ("setcaretblinktime", stubs::handle_accept_true),
    ("setdoubleclicktime", stubs::handle_accept_true),
    ("setmenuitembitmaps", stubs::handle_accept_true),
    ("setscrollpos", scroll::set_scroll_pos),
    ("setscrollrange", scroll::set_scroll_range),
    ("setsystemtimer", super::handle_set_timer),
    ("showscrollbar", stubs::handle_accept_true),
    ("subtractrect", super::rect::handle_subtract_rect),
    ("tabbedtextoutw", crate::gdi32::handle_text_out_w),
    ("validatergn", super::message::handle_validate_rect),
    ("waitmessage", wait_message),
    ("animatewindow", animate_window),
    ("broadcastsystemmessagew", stubs::handle_accept_true),
    ("closegestureinfohandle", stubs::handle_accept_true),
    ("getautorotationstate", get_auto_rotation_state),
    ("getclassword", window::handle_get_class_long_ptr_w),
    ("getgestureinfo", refuse),
    ("getmenuinfo", refuse),
    ("getshellwindow", refuse),
    ("getwindowdisplayaffinity", get_window_display_affinity),
    ("getwindowrgnbox", refuse),
    ("insendmessage", refuse),
    ("insendmessageex", refuse),
    ("loadkeyboardlayouta", stubs::handle_get_keyboard_layout),
    ("replymessage", refuse),
    ("setgestureconfig", stubs::handle_accept_true),
    ("unloadkeyboardlayout", stubs::handle_accept_true),
    ("dialogboxparama", super::handle_create_dialog_param_w),
    ("getclipboardformatnamea", crate::clipboard::handle_get_clipboard_format_name_a),
    ("getdisplayautorotationpreferences", get_display_auto_rotation_preferences),
    ("postthreadmessagea", stubs::handle_post_thread_message_w),
    ("charlowerbuffa", char_lower_buff_a),
    ("ddeabandontransaction", refuse),
    ("ddeaccessdata", refuse),
    ("ddegetdata", refuse),
    ("ddepostadvise", refuse),
    ("ddeunaccessdata", refuse),
    ("getpointerdeviceproperties", stubs::handle_get_pointer_no_pointer),
    ("getpointerframeinfo", stubs::handle_get_pointer_no_pointer),
    ("getpointerframeinfohistory", stubs::handle_get_pointer_no_pointer),
    ("getpointerframepeninfohistory", stubs::handle_get_pointer_no_pointer),
    ("getpointerinputtransform", stubs::handle_get_pointer_no_pointer),
    ("getrawpointerdevicedata", stubs::handle_get_pointer_no_pointer),
    ("iswindowindestroy", refuse),
    ("ntuserprivate2503", refuse),
    ("ntuserprivate2505", refuse),
    ("ntuserprivate2546", refuse),
    ("ntuserprivate2557", refuse),
    ("changedisplaysettingsw", refuse),
    ("charprevw", char_prev_w),
    ("enumdesktopsw", stubs::handle_accept_true),
    ("getmenucheckmarkdimensions", get_menu_check_mark_dimensions),
    ("gettabbedtextextentw", get_tabbed_text_extent_w),
    ("graystringw", refuse),
    ("ismenu", refuse),
    ("loadmenuindirectw", refuse),
    ("lookupiconidfromdirectoryex", refuse),
    ("menuitemfrompoint", minus_one),
    ("realchildwindowfrompoint", child_window_from_point),
    ("reuseddelparam", refuse),
    ("translatemdisysaccel", refuse),
    ("unpackddelparam", refuse),
}

/// `FALSE`, `NULL` or nothing found: WIE has no synthetic pointers, no second
/// desktop, no accessibility hooks and no icon or cursor files.
fn refuse(ctx: &mut HandlerContext<'_>) -> Answer {
    ctx.finish(0)
}

/// A program in WIE must not lock or shut down the Mac.
fn no_privilege(ctx: &mut HandlerContext<'_>) -> Answer {
    const ERROR_PRIVILEGE_NOT_HELD: u32 = 1314;
    ctx.state.process.last_error = ERROR_PRIVILEGE_NOT_HELD;
    ctx.finish(0)
}

/// `BOOL CopyRect(LPRECT, const RECT *)`.
fn copy_rect(ctx: &mut HandlerContext<'_>) -> Answer {
    let (dest, source) = (arg(ctx.engine, 0)?, arg(ctx.engine, 1)?);
    if dest == 0 || source == 0 {
        return ctx.finish(0);
    }
    let mut rect = [0_u8; 16];
    ctx.engine.mem_read(source, &mut rect)?;
    ctx.engine.mem_write(dest, &rect)?;
    ctx.finish(1)
}

/// `BOOL MapDialogRect(HWND, LPRECT)`: dialog units into pixels.
fn map_dialog_rect(ctx: &mut HandlerContext<'_>) -> Answer {
    let rect = arg(ctx.engine, 1)?;
    if rect == 0 {
        return ctx.finish(0);
    }
    let horizontal = (super::DIALOG_BASE_UNIT_X.cast_signed(), 4);
    let vertical = (super::DIALOG_BASE_UNIT_Y.cast_signed(), 8);
    for (offset, (base, units)) in [
        (0, horizontal),
        (4, vertical),
        (8, horizontal),
        (12, vertical),
    ] {
        let at = rect.wrapping_add(offset);
        let value = read_i32(ctx.engine, at)?;
        write_i32(ctx.engine, at, value.saturating_mul(base) / units)?;
    }
    ctx.finish(1)
}

/// `BOOL WaitMessage()`: a wait for no object and any message.
fn wait_message(ctx: &mut HandlerContext<'_>) -> Answer {
    const QS_ALLINPUT: u32 = 0x04ff;
    stubs::msg_wait_common(ctx, 0, 0, false, u32::MAX, QS_ALLINPUT, "WaitMessage")
}

/// `BOOL ScrollWindow(HWND, int, int, const RECT *, const RECT *)`: nothing is
/// moved; the program paints the whole window at its new position.
fn scroll_window(ctx: &mut HandlerContext<'_>) -> Answer {
    ctx.engine.write_rdx(0)?;
    ctx.engine.write_r8(1)?;
    window::handle_invalidate_rect(ctx)
}

/// `int GetUpdateRgn(HWND, HRGN, BOOL)`: all of a window that waits for a
/// paint.
fn get_update_rgn(ctx: &mut HandlerContext<'_>) -> Answer {
    let (hwnd, region) = (arg(ctx.engine, 0)?, arg(ctx.engine, 1)?);
    let window = find_window(ctx.state, hwnd);
    let pending = window
        .filter(|window| window.invalidated || window.flags.contains(WindowFlags::UPDATE_PENDING));
    let (width, height) = pending.map_or((0, 0), |window| (window.width, window.height));
    let kind = crate::gdi32::set_region(region, width, height);
    ctx.finish(kind)
}

/// `BOOL GetGUIThreadInfo(DWORD, PGUITHREADINFO)`: `DWORD cbSize, flags`, six
/// window handles from offset 8 and the caret's rectangle at 56.
fn get_gui_thread_info(ctx: &mut HandlerContext<'_>) -> Answer {
    let info = arg(ctx.engine, 1)?;
    if info == 0 {
        return ctx.finish(0);
    }
    let windows = ctx.state.window_state();
    let handles = [
        windows.active_window_handle,
        windows.focus_window_handle,
        windows.capture_window_handle,
        Hwnd::NULL,
        Hwnd::NULL,
        Hwnd::NULL,
    ];
    write_u32(ctx.engine, info.wrapping_add(4), 0)?;
    for (index, handle) in (0_u64..).zip(handles) {
        let at = info.wrapping_add(8 + index * 8);
        write_u64(ctx.engine, at, handle.as_u64())?;
    }
    ctx.engine.mem_write(info.wrapping_add(56), &[0; 16])?;
    ctx.finish(1)
}

/// `HWND GetLastActivePopup(HWND)`: the active window if the given one owns it,
/// or else the given one.
fn get_last_active_popup(ctx: &mut HandlerContext<'_>) -> Answer {
    let hwnd = arg(ctx.engine, 0)?;
    let active = ctx.state.window_state().active_window_handle.as_u64();
    let owned = active != 0 && window::class::owner_of(ctx.state, active) == hwnd;
    ctx.finish(if owned { active } else { hwnd })
}

/// `HWND GetTopWindow(HWND)`: the first child, or top-level window for NULL.
fn get_top_window(ctx: &mut HandlerContext<'_>) -> Answer {
    let parent = Hwnd::from(arg(ctx.engine, 0)?);
    let windows = &ctx.state.window_state().windows;
    let first = windows.iter().find(|child| child.parent_handle == parent);
    let first = first.map_or(0, |child| child.handle.as_u64());
    ctx.finish(first)
}

/// `int GetPriorityClipboardFormat(UINT *, int)`: the first format the clipboard
/// has, 0 for an empty one and -1 for none of them.
fn get_priority_clipboard_format(ctx: &mut HandlerContext<'_>) -> Answer {
    let list = arg(ctx.engine, 0)?;
    let count = arg(ctx.engine, 1)? & 0xffff;
    for index in 0..count {
        let format = read_u32(ctx.engine, list.wrapping_add(index * 4))?;
        if crate::clipboard::has_format(ctx.state, format) {
            return ctx.finish(u64::from(format));
        }
    }
    ctx.finish(0xffff_ffff)
}

/// `BOOL CalculatePopupWindowPosition(const POINT *anchor, const SIZE *size,
/// UINT flags, RECT *exclude, RECT *out)`: at the anchor.
///
/// shortcut: the excluded rectangle and the screen's edges are not looked at.
fn calculate_popup_window_position(ctx: &mut HandlerContext<'_>) -> Answer {
    const TPM_CENTERALIGN: u64 = 0x04;
    const TPM_RIGHTALIGN: u64 = 0x08;
    const TPM_VCENTERALIGN: u64 = 0x10;
    const TPM_BOTTOMALIGN: u64 = 0x20;
    let (anchor, size) = (arg(ctx.engine, 0)?, arg(ctx.engine, 1)?);
    let flags = arg(ctx.engine, 2)?;
    let out = arg(ctx.engine, 4)?;
    if anchor == 0 || size == 0 || out == 0 {
        return ctx.finish(0);
    }
    for (offset, centre, end) in [
        (0, TPM_CENTERALIGN, TPM_RIGHTALIGN),
        (4, TPM_VCENTERALIGN, TPM_BOTTOMALIGN),
    ] {
        let at = read_i32(ctx.engine, anchor.wrapping_add(offset))?;
        let length = read_i32(ctx.engine, size.wrapping_add(offset))?;
        let start = match flags {
            flags if flags & centre != 0 => at.saturating_sub(length / 2),
            flags if flags & end != 0 => at.saturating_sub(length),
            _ => at,
        };
        write_i32(ctx.engine, out.wrapping_add(offset), start)?;
        let end = start.saturating_add(length);
        write_i32(ctx.engine, out.wrapping_add(offset + 8), end)?;
    }
    ctx.finish(1)
}

/// `HWND ChildWindowFromPoint(HWND, POINT)`: the `Ex` form, skipping nothing.
fn child_window_from_point(ctx: &mut HandlerContext<'_>) -> Answer {
    ctx.engine.write_r8(0)?;
    stubs::handle_child_window_from_point_ex(ctx)
}

/// `BOOL DrawStateW(HDC, HBRUSH, DRAWSTATEPROC, LPARAM, WPARAM, x, y, cx, cy,
/// UINT)`: a text, an icon or a bitmap.
///
/// shortcut: a disabled one looks like an enabled one, and a picture the program
/// draws itself is left out; do both when a toolbar needs them.
fn draw_state_w(ctx: &mut HandlerContext<'_>) -> Answer {
    const TEXT: u64 = 1;
    const PREFIX_TEXT: u64 = 2;
    const ICON: u64 = 3;
    const BITMAP: u64 = 4;
    const SRCCOPY: u32 = 0x00cc_0020;
    let hdc = arg(ctx.engine, 0)?;
    let data = arg(ctx.engine, 3)?;
    let length = arg(ctx.engine, 4)?;
    let mut int = |index| super::low_i32(arg(ctx.engine, index)?, "DrawState");
    let (x, y, width, height) = (int(5)?, int(6)?, int(7)?, int(8)?);
    match arg(ctx.engine, 9)? & 0xf {
        TEXT | PREFIX_TEXT if data != 0 => {
            let length = if length == 0 {
                let text = super::read_guest_utf16_lossy(ctx.engine, data, 0x1000)?;
                text.encode_utf16().count() as u64
            } else {
                length
            };
            ctx.engine.write_rdx(u64::from(x.cast_unsigned()))?;
            ctx.engine.write_r8(u64::from(y.cast_unsigned()))?;
            ctx.engine.write_r9(data)?;
            // The fifth argument, behind the return address and the four homes.
            let slot = ctx.engine.read_rsp()?.wrapping_add(0x28);
            write_u64(ctx.engine, slot, length)?;
            return crate::gdi32::handle_text_out_w(ctx);
        }
        ICON => {
            let size = (width.unsigned_abs(), height.unsigned_abs());
            super::icon_draw::draw(ctx, hdc, data, (x, y), size)?;
        }
        BITMAP => {
            if let Some(image) = Image::of_bitmap(ctx.state, data) {
                let (width, height) = (image.width, image.height);
                let source = Some((Source::Image(image), (0, 0, width, height)));
                let _drawn = canvas::raster(ctx, hdc, (x, y, width, height), source, SRCCOPY)?;
            }
        }
        _ => {}
    }
    ctx.finish(1)
}

/// `HBITMAP LoadBitmapA/W(HINSTANCE, LPCTSTR)`: what `LoadImage` answers for a
/// bitmap.
fn load_bitmap(ctx: &mut HandlerContext<'_>) -> Answer {
    ctx.engine.write_r8(0)?;
    super::misc::handle_load_image_w(ctx)
}

fn is_char(ctx: &mut HandlerContext<'_>, test: fn(char) -> bool) -> Answer {
    let unit = u32::try_from(arg(ctx.engine, 0)? & 0xffff)?;
    ctx.finish(u64::from(char::from_u32(unit).is_some_and(test)))
}

/// `BOOL IsCharAlphaNumericW(WCHAR)`.
fn is_char_alpha_numeric_w(ctx: &mut HandlerContext<'_>) -> Answer {
    is_char(ctx, char::is_alphanumeric)
}

/// `BOOL IsCharLowerW(WCHAR)`.
fn is_char_lower_w(ctx: &mut HandlerContext<'_>) -> Answer {
    is_char(ctx, char::is_lowercase)
}

/// How many characters to convert: the count of the `Buff` forms, or up to and
/// with the NUL.
fn length<const COUNTED: bool>(
    ctx: &mut HandlerContext<'_>,
    source: u64,
    wide: bool,
) -> Result<usize> {
    const MAX_TEXT: u64 = 0x10_0000;
    if COUNTED {
        let count = arg(ctx.engine, 2)? & 0xffff_ffff;
        return Ok(usize::try_from(count.min(MAX_TEXT))?);
    }
    let size = if wide { 2 } else { 1 };
    let mut length = 0_u64;
    loop {
        let mut unit = [0_u8; 2];
        let at = source.wrapping_add(length * size);
        let unit = unit
            .get_mut(..usize::try_from(size)?)
            .context("one character")?;
        ctx.engine.mem_read(at, unit)?;
        length += 1;
        if unit.iter().all(|byte| *byte == 0) || length == MAX_TEXT {
            return Ok(usize::try_from(length)?);
        }
    }
}

/// `CharToOemA`, `OemToCharA` and their `Buff` forms, `(source, dest)`: WIE's two
/// 8-bit code pages hold the same characters.
fn copy_ansi<const COUNTED: bool>(ctx: &mut HandlerContext<'_>) -> Answer {
    let (source, dest) = (arg(ctx.engine, 0)?, arg(ctx.engine, 1)?);
    if source == 0 || dest == 0 {
        return ctx.finish(0);
    }
    let mut text = vec![0_u8; length::<COUNTED>(ctx, source, false)?];
    ctx.engine.mem_read(source, &mut text)?;
    ctx.engine.mem_write(dest, &text)?;
    ctx.finish(1)
}

/// `CharToOemW(LPCWSTR, LPSTR)` and `CharToOemBuffW`.
fn wide_to_oem<const COUNTED: bool>(ctx: &mut HandlerContext<'_>) -> Answer {
    let (source, dest) = (arg(ctx.engine, 0)?, arg(ctx.engine, 1)?);
    if source == 0 || dest == 0 {
        return ctx.finish(0);
    }
    let mut text = vec![0_u8; length::<COUNTED>(ctx, source, true)? * 2];
    ctx.engine.mem_read(source, &mut text)?;
    let units = text.as_chunks::<2>().0.iter();
    let units: Vec<u16> = units.map(|unit| u16::from_le_bytes(*unit)).collect();
    let bytes = wide_to_multibyte(CP_OEMCP, &units).unwrap_or_default();
    ctx.engine.mem_write(dest, &bytes)?;
    ctx.finish(1)
}

/// `OemToCharW(LPCSTR, LPWSTR)` and `OemToCharBuffW`.
fn oem_to_wide<const COUNTED: bool>(ctx: &mut HandlerContext<'_>) -> Answer {
    let (source, dest) = (arg(ctx.engine, 0)?, arg(ctx.engine, 1)?);
    if source == 0 || dest == 0 {
        return ctx.finish(0);
    }
    let mut text = vec![0_u8; length::<COUNTED>(ctx, source, false)?];
    ctx.engine.mem_read(source, &mut text)?;
    let units = multibyte_to_wide(CP_OEMCP, &text);
    let bytes: Vec<u8> = units.iter().flat_map(|unit| unit.to_le_bytes()).collect();
    ctx.engine.mem_write(dest, &bytes)?;
    ctx.finish(1)
}

/// `AnimateWindow(window, milliseconds, flags)`: shown or hidden at once.
fn animate_window(ctx: &mut HandlerContext<'_>) -> Answer {
    const AW_HIDE: u64 = 0x1_0000;
    const AW_ACTIVATE: u64 = 0x2_0000;
    let command = match arg(ctx.engine, 2)? {
        flags if flags & AW_HIDE != 0 => 0,     // SW_HIDE
        flags if flags & AW_ACTIVATE != 0 => 5, // SW_SHOW
        _ => 8,                                 // SW_SHOWNA
    };
    ctx.engine.write_rdx(command)?;
    let answer = super::handle_show_window(ctx)?;
    ctx.engine.write_rax(1)?;
    Ok(WinApiHandlerResult {
        return_value: 1,
        ..answer
    })
}

/// `GetAutoRotationState(*state)`: a Mac's screen does not turn.
fn get_auto_rotation_state(ctx: &mut HandlerContext<'_>) -> Answer {
    const AR_NOT_SUPPORTED: u32 = 0x20;
    let state = arg(ctx.engine, 0)?;
    write_u32(ctx.engine, state, AR_NOT_SUPPORTED)?;
    ctx.finish(1)
}

/// `BOOL GetDisplayAutoRotationPreferences(ORIENTATION_PREFERENCE *pOrientation)`:
/// writes `ORIENTATION_PREFERENCE_NONE` (0) and succeeds.
fn get_display_auto_rotation_preferences(ctx: &mut HandlerContext<'_>) -> Answer {
    let out = arg(ctx.engine, 0)?;
    if out != 0 {
        write_u32(ctx.engine, out, 0)?;
    }
    ctx.finish(1)
}

/// `GetWindowDisplayAffinity(window, *affinity)`: `WDA_NONE`.
fn get_window_display_affinity(ctx: &mut HandlerContext<'_>) -> Answer {
    let affinity = arg(ctx.engine, 1)?;
    write_u32(ctx.engine, affinity, 0)?;
    ctx.finish(1)
}

/// `DWORD CharLowerBuffA(LPSTR lpsz, DWORD cchLength)`: ASCII-lowercase in place.
fn char_lower_buff_a(ctx: &mut HandlerContext<'_>) -> Answer {
    let ptr = arg(ctx.engine, 0)?;
    let count = arg(ctx.engine, 1)? & 0xffff_ffff;
    if ptr == 0 || count == 0 {
        return ctx.finish(0);
    }
    let len = usize::try_from(count.min(0x10_0000))?;
    let mut buf = vec![0_u8; len];
    ctx.engine.mem_read(ptr, &mut buf)?;
    for byte in &mut buf {
        byte.make_ascii_lowercase();
    }
    ctx.engine.mem_write(ptr, &buf)?;
    ctx.finish(u64::try_from(len)?)
}

/// `LPWSTR CharPrevW(LPCWSTR lpszStart, LPCWSTR lpszCurrent)`.
fn char_prev_w(ctx: &mut HandlerContext<'_>) -> Answer {
    let start = arg(ctx.engine, 0)?;
    let current = arg(ctx.engine, 1)?;
    let prev = if current > start {
        current.saturating_sub(2)
    } else {
        start
    };
    ctx.finish(prev)
}

/// `LONG GetMenuCheckMarkDimensions()`: standard 15x15 checkmark.
fn get_menu_check_mark_dimensions(ctx: &mut HandlerContext<'_>) -> Answer {
    ctx.finish((15_u64 << 16) | 15_u64)
}

/// `DWORD GetTabbedTextExtentW(HDC, LPCWSTR lpString, int chCount, int nTabPositions, const INT *lpnTabStopPositions)`.
fn get_tabbed_text_extent_w(ctx: &mut HandlerContext<'_>) -> Answer {
    let count = arg(ctx.engine, 2)?.cast_signed() as i32;
    let chars = u32::try_from(count.max(0)).unwrap_or(0);
    let width = chars.saturating_mul(8) & 0xffff;
    let height = 16_u32;
    ctx.finish(u64::from((height << 16) | width))
}

/// `-1` (`0xFFFF_FFFF`): no item at point (`MenuItemFromPoint`).
fn minus_one(ctx: &mut HandlerContext<'_>) -> Answer {
    ctx.finish(0xFFFF_FFFF)
}
