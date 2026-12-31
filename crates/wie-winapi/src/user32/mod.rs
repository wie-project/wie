//! USER32 handlers: window management, messages, dialogs, controls, input,
//! menus, and display. Submodules split handlers by concern; this file
//! re-exports the shared guest-memory/string helpers and fake handles.

pub(crate) use crate::guest_layout::{Msg, WindowPlacement};
pub(crate) use crate::guest_memory::{
    checked_address, read_bytes as read_guest_bytes, read_i32, read_typed_copy, read_u32, read_u64,
    with_typed_read, with_typed_write, write_bytes as write_guest_bytes,
    write_i32 as write_guest_i32, write_typed_copy, write_u32 as write_guest_u32,
    write_u64 as write_guest_u64,
};
pub(crate) use crate::guest_string::{
    read_ansi_lossy as read_guest_ansi_lossy, read_arg_string,
    read_utf16_lossy as read_guest_utf16_lossy, write_ansi_c_string as write_guest_ansi_c_string,
    write_fixed_ansi as write_guest_fixed_ansi, write_fixed_utf16 as write_guest_fixed_utf16,
    write_out_string, write_utf16_c_string as write_guest_utf16_c_string,
};
pub(crate) use crate::state::WindowFlags;
pub(crate) use crate::{
    GuestCallbackRequest, HandlerContext, MessageQueueIdlePolicy, OuterReturn, QueuedWindowMessage,
    TimerRecord, WinApiControlSignal, WinApiHandlerResult, WinApiState, WindowClassRecord,
    WindowRecord, WindowsHookRecord,
};
pub(crate) use anyhow::{Context, Result};

pub(crate) const FAKE_ICON_HANDLE: u64 = 0x0000_0000_6600_0001;
pub(crate) const FAKE_CURSOR_HANDLE: u64 = 0x0000_0000_6600_0002;
/// A stock cursor other than the arrow is this plus its `IDC_*` id, so the
/// handle `SetCursor` gets still names the shape.
const STOCK_CURSOR_BASE: u64 = 0x0000_0000_6600_0000;
/// A cursor without a visible pixel, which is how Qt hides the pointer.
pub(crate) const BLANK_CURSOR_HANDLE: u64 = 0x0000_0000_6600_0003;
/// `IDC_ARROW` and the last `IDC_*` id (winuser.h).
const IDC_FIRST: u64 = 32512;
const IDC_LAST: u64 = 32671;

/// The handle `LoadCursor(NULL, id)` answers.
pub(crate) fn stock_cursor_handle(id: u64) -> u64 {
    if id > IDC_FIRST && id <= IDC_LAST {
        STOCK_CURSOR_BASE + id
    } else {
        FAKE_CURSOR_HANDLE
    }
}

/// The `IDC_*` id a cursor handle stands for; the arrow when it names none.
pub(crate) fn stock_cursor_id(handle: u64) -> u32 {
    handle
        .checked_sub(STOCK_CURSOR_BASE)
        .filter(|id| (IDC_FIRST..=IDC_LAST).contains(id))
        .and_then(|id| u32::try_from(id).ok())
        .unwrap_or(32512)
}
pub(crate) const IDOK: u64 = 1;
pub(crate) const IDCANCEL: u64 = 2;
// MessageBox return constants used only by the cfg(test) MB_YESNO bridge tests
// (state/tests.rs); kept for the MessageBox return-value surface.
#[allow(dead_code)]
pub(crate) const IDYES: u64 = 6;
#[allow(dead_code)]
pub(crate) const IDNO: u64 = 7;

pub(crate) const WM_MDICREATE: u32 = wm::WinMsg::WM_MDICREATE.as_u32();
pub(crate) const FAKE_MONITOR_HANDLE: u64 = 0x0000_0000_6600_0010;
pub(crate) const DISPLAY_DEVICE_ATTACHED_TO_DESKTOP: u32 = 0x0000_0001;
pub(crate) const DISPLAY_DEVICE_PRIMARY_DEVICE: u32 = 0x0000_0004;
pub(crate) const FAKE_WINDOW_HANDLE: u64 = 0x0000_0000_6600_0100;
pub(crate) const FAKE_DEVICE_CONTEXT_HANDLE: u64 = 0x0000_0000_6600_0200;
pub(crate) const FAKE_IMAGE_HANDLE: u64 = 0x0000_0000_6600_0300;
pub(crate) const FAKE_DESKTOP_WINDOW_HANDLE: u64 = 0x0000_0000_6600_0110;
/// The `HPOWERNOTIFY` a successful `RegisterSuspendResumeNotification` hands
/// back. WIE never suspends the session, so the registration never fires.
pub(crate) const FAKE_POWER_NOTIFY_HANDLE: u64 = 0x0000_0000_6600_0120;
pub(crate) const FAKE_SYSTEM_COLOR_BRUSH_BASE: u64 = 0x0000_0000_6601_0000;

pub(crate) const DIALOG_BASE_UNIT_X: u32 = 8;
pub(crate) const DIALOG_BASE_UNIT_Y: u32 = 16;

// Standard window styles (winuser.h).
pub(crate) const WS_CHILD: u32 = 0x4000_0000;
pub(crate) const WS_POPUP: u32 = 0x8000_0000;
pub(crate) const WS_VISIBLE: u32 = 0x1000_0000;
/// `WS_DISABLED` — the window takes neither the mouse nor the keyboard.
pub const WS_DISABLED: u32 = 0x0800_0000;
pub(crate) const WS_CLIPCHILDREN: u32 = 0x0200_0000;
/// `WS_CAPTION` — `WS_BORDER | WS_DLGFRAME` (winuser.h): the window draws a
/// title bar. The host draws native window chrome exactly for a guest that asks
/// for it; a borderless/`WS_POPUP` guest (a fullscreen SDL window) asks for
/// none.
pub(crate) const WS_CAPTION: u32 = 0x00C0_0000;
/// `WS_THICKFRAME` — the resize border, i.e. Windows' "is this window
/// user-resizable".
pub(crate) const WS_THICKFRAME: u32 = 0x0004_0000;
/// Control style: the control can receive keyboard focus via Tab navigation.
pub(crate) const WS_TABSTOP: u32 = 0x0001_0000;

pub(crate) const WM_QUIT: u32 = wm::WinMsg::WM_QUIT.as_u32();

pub(crate) const WM_INITDIALOG: u32 = wm::WinMsg::WM_INITDIALOG.as_u32();

// Virtual-key codes used by IsDialogMessage navigation and EDIT caret
// movement (winuser.h).
pub(crate) const VK_TAB: u64 = 0x09;
pub(crate) const VK_RETURN: u64 = 0x0D;
pub(crate) const VK_SHIFT: u64 = 0x10;
pub(crate) const VK_CONTROL: u64 = 0x11;
pub(crate) const VK_ESCAPE: u64 = 0x1B;
pub(crate) const VK_SPACE: u64 = 0x20;
pub(crate) const VK_PRIOR: u64 = 0x21; // Page Up
pub(crate) const VK_NEXT: u64 = 0x22; // Page Down
pub(crate) const VK_END: u64 = 0x23;
pub(crate) const VK_HOME: u64 = 0x24;
pub(crate) const VK_LEFT: u64 = 0x25;
pub(crate) const VK_UP: u64 = 0x26;
pub(crate) const VK_RIGHT: u64 = 0x27;
pub(crate) const VK_DOWN: u64 = 0x28;
pub(crate) const VK_DELETE: u64 = 0x2E;

/// The high bit of a keyboard-state byte (`GetKeyState`/`KeyboardState`): the
/// key is down. The keyboard-state slot holds one byte per VK code; the low
/// seven bits are the toggle state, so "pressed" is bit 7.
pub(crate) const KEY_STATE_DOWN: u8 = 0x80;

pub(crate) const WM_KEYDOWN: u32 = wm::WinMsg::WM_KEYDOWN.as_u32();
pub(crate) const WM_KEYUP: u32 = wm::WinMsg::WM_KEYUP.as_u32();
pub(crate) const WM_CHAR: u32 = wm::WinMsg::WM_CHAR.as_u32();
pub(crate) const WM_DEADCHAR: u32 = wm::WinMsg::WM_DEADCHAR.as_u32();
pub(crate) const WM_SYSKEYDOWN: u32 = wm::WinMsg::WM_SYSKEYDOWN.as_u32();
pub(crate) const WM_SYSKEYUP: u32 = wm::WinMsg::WM_SYSKEYUP.as_u32();
pub(crate) const WM_SYSCHAR: u32 = wm::WinMsg::WM_SYSCHAR.as_u32();
pub(crate) const WM_SYSDEADCHAR: u32 = wm::WinMsg::WM_SYSDEADCHAR.as_u32();
pub(crate) const WM_CREATE: u32 = wm::WinMsg::WM_CREATE.as_u32();
/// WM_NCCREATE — the message `CreateWindowEx` sends before `WM_CREATE`.
pub(crate) const WM_NCCREATE: u32 = wm::WinMsg::WM_NCCREATE.as_u32();
pub(crate) const WM_DESTROY: u32 = wm::WinMsg::WM_DESTROY.as_u32();
#[allow(dead_code)] // used only from cfg(test) state/tests.rs (status-bar WM_SIZE)
pub(crate) const WM_SIZE: u32 = wm::WinMsg::WM_SIZE.as_u32();
pub(crate) const WM_SETFOCUS: u32 = wm::WinMsg::WM_SETFOCUS.as_u32();
pub(crate) const WM_KILLFOCUS: u32 = wm::WinMsg::WM_KILLFOCUS.as_u32();
pub(crate) const WM_PAINT: u32 = wm::WinMsg::WM_PAINT.as_u32();
pub(crate) const WM_CLOSE: u32 = wm::WinMsg::WM_CLOSE.as_u32();
pub(crate) const WM_ERASEBKGND: u32 = wm::WinMsg::WM_ERASEBKGND.as_u32();
/// WM_SETFONT — store the HFONT a window/control draws its text with
/// (DefWindowProc semantics; notepad sends this to its EDIT after creation).
pub(crate) const WM_SETFONT: u32 = wm::WinMsg::WM_SETFONT.as_u32();
/// WM_GETFONT — the stored HFONT (0 when never set).
pub(crate) const WM_GETFONT: u32 = wm::WinMsg::WM_GETFONT.as_u32();
pub(crate) const WM_CONTEXTMENU: u32 = wm::WinMsg::WM_CONTEXTMENU.as_u32();
/// WM_INPUT (winuser.h:1173) — the raw-input delivery message; the constant
/// lives on [`wm::WinMsg`] with the rest of the table and is aliased here so
/// the RawInput lane names it like every other `WM_*`.
pub(crate) const WM_INPUT: u32 = wm::WinMsg::WM_INPUT.as_u32();
pub(crate) const WM_COMMAND: u32 = wm::WinMsg::WM_COMMAND.as_u32();
pub(crate) const WM_TIMER: u32 = wm::WinMsg::WM_TIMER.as_u32();
#[cfg(test)]
pub(crate) const WM_LBUTTONDOWN: u32 = wm::WinMsg::WM_LBUTTONDOWN.as_u32();
// Clipboard edit messages (Task 2.6): `u32` aliases survive only for the lib
// tests — the control dispatch matches these via `WinMsg`.
#[cfg(test)]
pub(crate) const WM_CUT: u32 = wm::WinMsg::WM_CUT.as_u32();
#[cfg(test)]
pub(crate) const WM_COPY: u32 = wm::WinMsg::WM_COPY.as_u32();
#[cfg(test)]
pub(crate) const WM_PASTE: u32 = wm::WinMsg::WM_PASTE.as_u32();
#[cfg(test)]
pub(crate) const WM_CLEAR: u32 = wm::WinMsg::WM_CLEAR.as_u32();
#[cfg(test)]
pub(crate) const WM_UNDO: u32 = wm::WinMsg::WM_UNDO.as_u32();
pub(crate) const SC_CLOSE: u64 = 0xF060;
pub(crate) const SC_MOVE: u64 = 0xF010;

// List-box messages (winuser.h); the LISTBOX/COMBOBOX dispatch matches these
// via `WinMsg` — the `u32` aliases survive only for the lib tests.
#[cfg(test)]
pub(crate) const LB_ADDSTRING: u32 = wm::WinMsg::LB_ADDSTRING.as_u32();
#[cfg(test)]
pub(crate) const LB_SETCURSEL: u32 = wm::WinMsg::LB_SETCURSEL.as_u32();
#[cfg(test)]
pub(crate) const LB_GETCURSEL: u32 = wm::WinMsg::LB_GETCURSEL.as_u32();

// Edit-control messages (winuser.h); `u32` aliases survive only for the lib
// tests — the dispatch matches these via `WinMsg`.
#[cfg(test)]
pub(crate) const EM_GETSEL: u32 = wm::WinMsg::EM_GETSEL.as_u32();
#[cfg(test)]
pub(crate) const EM_SETSEL: u32 = wm::WinMsg::EM_SETSEL.as_u32();
#[cfg(test)]
pub(crate) const EM_CANUNDO: u32 = wm::WinMsg::EM_CANUNDO.as_u32();
#[cfg(test)]
pub(crate) const EM_SCROLLCARET: u32 = wm::WinMsg::EM_SCROLLCARET.as_u32();
#[cfg(test)]
pub(crate) const EM_GETMODIFY: u32 = wm::WinMsg::EM_GETMODIFY.as_u32();
#[cfg(test)]
pub(crate) const EM_SETMODIFY: u32 = wm::WinMsg::EM_SETMODIFY.as_u32();
#[cfg(test)]
pub(crate) const EM_GETLINECOUNT: u32 = wm::WinMsg::EM_GETLINECOUNT.as_u32();
#[cfg(test)]
pub(crate) const EM_LINEINDEX: u32 = wm::WinMsg::EM_LINEINDEX.as_u32();
#[cfg(test)]
pub(crate) const EM_SETHANDLE: u32 = wm::WinMsg::EM_SETHANDLE.as_u32();
#[cfg(test)]
pub(crate) const EM_GETHANDLE: u32 = wm::WinMsg::EM_GETHANDLE.as_u32();
#[cfg(test)]
pub(crate) const EM_LINELENGTH: u32 = wm::WinMsg::EM_LINELENGTH.as_u32();
#[cfg(test)]
pub(crate) const EM_REPLACESEL: u32 = wm::WinMsg::EM_REPLACESEL.as_u32();
#[cfg(test)]
pub(crate) const EM_GETLINE: u32 = wm::WinMsg::EM_GETLINE.as_u32();
#[cfg(test)]
pub(crate) const EM_LIMITTEXT: u32 = wm::WinMsg::EM_LIMITTEXT.as_u32();
#[cfg(test)]
pub(crate) const EM_UNDO: u32 = wm::WinMsg::EM_UNDO.as_u32();
#[cfg(test)]
pub(crate) const EM_LINEFROMCHAR: u32 = wm::WinMsg::EM_LINEFROMCHAR.as_u32();
#[cfg(test)]
pub(crate) const EM_SETTABSTOPS: u32 = wm::WinMsg::EM_SETTABSTOPS.as_u32();
#[cfg(test)]
pub(crate) const EM_EMPTYUNDOBUFFER: u32 = wm::WinMsg::EM_EMPTYUNDOBUFFER.as_u32();
#[cfg(test)]
pub(crate) const EM_GETFIRSTVISIBLELINE: u32 = wm::WinMsg::EM_GETFIRSTVISIBLELINE.as_u32();
#[cfg(test)]
pub(crate) const EM_GETLIMITTEXT: u32 = wm::WinMsg::EM_GETLIMITTEXT.as_u32();
#[cfg(test)]
pub(crate) const EM_POSFROMCHAR: u32 = wm::WinMsg::EM_POSFROMCHAR.as_u32();
#[cfg(test)]
pub(crate) const EM_SELECTIONTYPE: u32 = wm::WinMsg::EM_SELECTIONTYPE.as_u32();

// Control notification codes / DLGC_* dialog codes (winuser.h).
pub(crate) const BN_CLICKED: u64 = 0;
/// EDIT notification code: the text changed.
///
/// winuser.h value 0x0300 (the EN_* codes live in the 0x0100..0x0602 range,
/// NOT the small LBN_*/BN_* numbers — the previous 1 never matched a guest's
/// `HIWORD(wParam) == EN_CHANGE` check, e.g. notepad's status-bar update).
pub(crate) const EN_CHANGE: u64 = 0x0300;
/// EDIT notification code: the user scrolled horizontally (winuser.h 0x0601).
pub(crate) const EN_HSCROLL: u64 = 0x0601;
/// EDIT notification code: the user scrolled vertically (winuser.h 0x0602).
pub(crate) const EN_VSCROLL: u64 = 0x0602;
/// LISTBOX notification code: the selection changed.
pub(crate) const LBN_SELCHANGE: u64 = 1;
/// `WM_GETDLGCODE` for an EDIT: wants character input. (WinUser.h: 0x0080;
/// the previous 0x2000 was actually DLGC_BUTTON's value.)
pub(crate) const DLGC_WANTCHARS: u64 = 0x0080;
/// `WM_GETDLGCODE` for a push button.
pub(crate) const DLGC_BUTTON: u64 = 0x2000;
/// `WM_GETDLGCODE` when the button carries `BS_DEFPUSHBUTTON` (Enter default).
pub(crate) const DLGC_DEFPUSHBUTTON: u64 = 0x0010;
/// `WM_GETDLGCODE` when the button is a plain (non-default) push button.
pub(crate) const DLGC_UNDEFPUSHBUTTON: u64 = 0x0020;
/// Button style: the dialog default button (Enter activates it).
pub(crate) const BS_DEFPUSHBUTTON: u32 = 0x0000_0001;
/// The bits of a button's style that hold its type: a number, not flags.
pub(crate) const BS_TYPEMASK: u32 = 0x0000_000F;
/// Button state bit reported by `BM_GETSTATE`: the button is pressed.
pub(crate) const BST_PUSHED: u64 = 0x0004;
/// Button state bit reported by `BM_GETSTATE`: the button has keyboard focus.
pub(crate) const BST_FOCUS: u64 = 0x0008;
/// Button check state (`BM_GETCHECK`/`BM_SETCHECK`, `IsDlgButtonChecked`): not
/// checked.
pub(crate) const BST_UNCHECKED: u8 = 0x0000;
/// Button check state: checked.
pub(crate) const BST_CHECKED: u8 = 0x0001;
/// Button check state: indeterminate (`BS_3STATE` / `BS_AUTO3STATE` only).
pub(crate) const BST_INDETERMINATE: u8 = 0x0002;
/// Button messages: `BM_GETSTATE` (read pressed/focus state); `u32` aliases
/// survive only for the lib tests — the dispatch matches these via `WinMsg`.
#[cfg(test)]
pub(crate) const BM_GETSTATE: u32 = wm::WinMsg::BM_GETSTATE.as_u32();
/// Button messages: `BM_SETSTATE` (write the pressed state, no click).
#[cfg(test)]
pub(crate) const BM_SETSTATE: u32 = wm::WinMsg::BM_SETSTATE.as_u32();
/// Button messages: `BM_CLICK` (programmatic activation → `BN_CLICKED`).
#[cfg(test)]
pub(crate) const BM_CLICK: u32 = wm::WinMsg::BM_CLICK.as_u32();

// TrackMouseEvent flags (winuser.h).
pub(crate) const TME_HOVER: u32 = 0x0000_0001;
pub(crate) const TME_LEAVE: u32 = 0x0000_0002;
pub(crate) const TME_CANCEL: u32 = 0x8000_0000;

// GetSysColor color INDICES (winuser.h) — the `nIndex` argument, NOT the 0RGB
// values they resolve to (`window::geom::sys_color` holds that mapping). The
// controls module's `COLOR_*` constants are RGB VALUES for a few of these
// (e.g. `controls::COLOR_WINDOW` is the white `GetSysColor(COLOR_WINDOW)`
// result); the index names live here so both read naturally at their sites.
pub(crate) const COLOR_SCROLLBAR: u32 = 0;
pub(crate) const COLOR_BACKGROUND: u32 = 1;
pub(crate) const COLOR_ACTIVECAPTION: u32 = 2;
pub(crate) const COLOR_INACTIVECAPTION: u32 = 3;
pub(crate) const COLOR_WINDOW: u32 = 5;
pub(crate) const COLOR_WINDOWFRAME: u32 = 6;
pub(crate) const COLOR_MENUTEXT: u32 = 7;
pub(crate) const COLOR_WINDOWTEXT: u32 = 8;
pub(crate) const COLOR_CAPTIONTEXT: u32 = 9;
pub(crate) const COLOR_ACTIVEBORDER: u32 = 10;
pub(crate) const COLOR_INACTIVEBORDER: u32 = 11;
pub(crate) const COLOR_APPWORKSPACE: u32 = 12;
pub(crate) const COLOR_HIGHLIGHT: u32 = 13;
pub(crate) const COLOR_HIGHLIGHTTEXT: u32 = 14;
pub(crate) const COLOR_BTNSHADOW: u32 = 16;
pub(crate) const COLOR_GRAYTEXT: u32 = 17;
pub(crate) const COLOR_BTNTEXT: u32 = 18;
pub(crate) const COLOR_BTNHIGHLIGHT: u32 = 20;
pub(crate) const COLOR_3DDKSHADOW: u32 = 21;
pub(crate) const COLOR_3DLIGHT: u32 = 22;
pub(crate) const COLOR_INFOBK: u32 = 24;

pub mod accel;
mod charfmt;
mod compat;
pub(crate) use compat::EXPORTS as COMPAT_EXPORTS;
pub mod controls;
pub mod dc;
pub mod dde;
pub mod dialog;
pub mod display;
pub mod dragdrop;
pub mod draw;
mod enum_caret;
pub(crate) use enum_caret::continue_window_enumeration;
mod extract_icons;
pub(crate) mod icon_draw;
pub mod icons;
pub mod input;
pub mod lang;
pub mod menu;
pub mod message;
pub mod misc;
pub mod popup_menu;
pub mod raw_input;
pub mod rect;
pub mod scancodes;
mod scroll;
pub use scroll::{ScrollBar, handle_set_scroll_info};
pub mod stubs;
pub mod window;
pub mod wm;
pub use accel::*;
pub use controls::*;
pub use dc::*;
pub use dde::*;
pub use dialog::*;
pub use display::*;
pub use dragdrop::*;
pub use draw::*;
pub use input::*;
pub use lang::*;
pub use menu::*;
pub use message::*;
pub use misc::*;
pub(crate) use popup_menu::call_window_then_again;
pub use popup_menu::{handle_track_popup_menu, handle_track_popup_menu_ex};
pub use raw_input::*;
pub use rect::*;
pub use stubs::*;
pub use window::*;
pub use wm::*;

pub(crate) fn low_i32(value: u64, name: &str) -> Result<i32> {
    let low_value = value & u64::from(u32::MAX);

    let low = u32::try_from(low_value).with_context(|| format!("{name} does not fit u32"))?;

    Ok(i32::from_ne_bytes(low.to_ne_bytes()))
}

pub(crate) fn write_window_rect(
    engine: &mut dyn wie_cpu::CpuEngine,
    rect_va: u64,
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
) -> Result<()> {
    write_guest_i32(engine, rect_va, left)?;

    write_guest_i32(engine, checked_address(rect_va, 4, "RECT.top"), top)?;

    write_guest_i32(engine, checked_address(rect_va, 8, "RECT.right"), right)?;

    write_guest_i32(engine, checked_address(rect_va, 12, "RECT.bottom"), bottom)?;

    Ok(())
}

/// `GWLP_WNDPROC` (-4) as the zero-extended `u64` a Win64
/// `Get/SetWindowLongPtr*` index register carries it (MSVC emits
/// `mov edx, -4`, writing `0xFFFF_FFFC`).
pub(crate) const GWLP_WNDPROC_RAW: u64 = 0xFFFF_FFFC;

/// `GWLP_WNDPROC` (-4) as the SIGNED index — what the raw value denotes after
/// `window_long_ptr_index` reinterprets it (the comparison form used when the
/// raw zero-extended form has already been decoded).
pub(crate) const GWLP_WNDPROC: i64 = -4;

/// `GWLP_HWNDPARENT` (-8) — the owner of a top-level window.
pub(crate) const GWLP_HWNDPARENT: u64 = 0xFFFF_FFF8;
/// The same index as [`window_long_ptr_index`] stores it.
pub(crate) const GWLP_HWNDPARENT_INDEX: i64 = -8;

/// `GWL_STYLE` (-16) — `Get/SetWindowLong( Ptr )` index of the window style.
pub(crate) const GWL_STYLE: i64 = -16;

/// `GWL_EXSTYLE` (-20) — the extended style index.
pub(crate) const GWL_EXSTYLE: i64 = -20;

/// What the presenter must mirror about a guest window's frame, derived from
/// its Win32 style bits.
///
/// The host is a macOS window manager, not a Win32 one: it can only draw chrome
/// or not, and allow edge-dragging or not. Those are exactly the two questions
/// `WS_CAPTION` / `WS_THICKFRAME` answer, so the guest's style is reduced to
/// them here — the one place that knows the bit values — and the CLI never
/// needs a winuser.h constant of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FrameStyle {
    /// The guest wants a title bar (`WS_CAPTION`).
    pub decorated: bool,
    /// The guest wants a resize border (`WS_THICKFRAME`).
    pub resizable: bool,
    /// The guest wants a title bar and draws it itself, in its client area.
    pub own_caption: bool,
}

impl FrameStyle {
    /// Whether this is a window of its own, with a title bar somebody draws,
    /// and not a menu, a tooltip or a fullscreen surface.
    #[must_use]
    pub fn is_titled(self) -> bool {
        self.decorated || self.own_caption
    }

    /// Reduce a guest window style (the `GWL_STYLE` value) to the two frame
    /// decisions the host can act on.
    #[must_use]
    pub fn from_guest_style(style: u32) -> Self {
        Self {
            decorated: style & WS_CAPTION != 0,
            resizable: style & WS_THICKFRAME != 0,
            own_caption: false,
        }
    }
}

/// Reinterpret a raw `GetWindowLongPtr*` index (a zero-extended `i32`) as
/// the signed `i64` slot it denotes.
///
/// Only the low 32 bits carry the index; the upper bits of the Win64 index
/// register are unspecified (MSVC zero-extends, but sign-extension also
/// occurs in practice), so they are masked off rather than rejected.
pub(crate) fn window_long_ptr_index(index_raw: u64, api_name: &str) -> Result<i64> {
    let index_low = u32::try_from(index_raw & u64::from(u32::MAX))
        .with_context(|| format!("{api_name} index does not fit in u32"))?;

    Ok(i64::from(i32::from_ne_bytes(index_low.to_ne_bytes())))
}

/// The window record's own style field for a `GWL_STYLE` / `GWL_EXSTYLE` index.
///
/// `-16` / `-20` are the style indices, and Windows reads them from the window
/// itself, not from a slot that starts at 0: the style a window was CREATED
/// with is what `GetWindowLong(hwnd, GWL_STYLE)` must report, and a
/// `SetWindowLong(hwnd, GWL_STYLE, …)` is what a guest uses to switch its frame
/// (`SDL_SetWindowBordered`, fullscreen). Both halves live on the record here,
/// which is also what the presenter mirrors.
fn style_slot(index: i64) -> Option<StyleSlot> {
    match index {
        GWL_STYLE => Some(StyleSlot::Style),
        GWL_EXSTYLE => Some(StyleSlot::Extended),
        _ => None,
    }
}

#[derive(Clone, Copy)]
enum StyleSlot {
    Style,
    Extended,
}

/// Read the record's style field for `slot`, or 0 when the window is unknown
/// (Windows reports 0 for a bad `HWND` too).
fn window_style_of(state: &mut WinApiState, window_handle: u64, slot: StyleSlot) -> u32 {
    let caller = state.process.process_id;
    match (find_window(state, window_handle), slot) {
        (Some(window), StyleSlot::Style) => window.style,
        (Some(window), StyleSlot::Extended) => window.extended_style,
        // Another process's window: a reader wants its frame and visibility.
        (None, StyleSlot::Style) => crate::present::peer_windows::foreign_window(
            window_handle,
            caller,
        )
        .map_or(0, |window| {
            let visible = if window.visible { WS_VISIBLE } else { 0 };
            (window.style & !WS_VISIBLE) | visible
        }),
        (None, StyleSlot::Extended) => 0,
    }
}

/// The procedure of a window whose class is the guest's own, for the
/// `GWLP_WNDPROC` index: what every message goes to, so replacing it subclasses
/// the window. A built-in control has none and keeps its subclass in the slot
/// table.
fn guest_window_proc(state: &mut WinApiState, window_handle: u64, index: i64) -> Option<&mut u64> {
    let handle = crate::handles::Hwnd::from(window_handle);
    let windows = state.window_state().windows.iter_mut();
    windows
        .filter(|window| index == GWLP_WNDPROC && window.window_proc != 0)
        .find(|window| window.handle == handle)
        .map(|window| &mut window.window_proc)
}

/// Read the stored value for `(window_handle, index)`, or 0 if never set.
///
/// `GWL_STYLE` / `GWL_EXSTYLE` answer from the window record (see
/// [`style_slot`]); every other index is the per-window slot table a guest uses
/// for its own `SetWindowLongPtr` payloads.
pub(crate) fn get_window_long_ptr_value(
    window_handle: u64,
    index_raw: u64,
    state: &mut WinApiState,
    api_name: &str,
) -> Result<u64> {
    let index = window_long_ptr_index(index_raw, api_name)?;

    if let Some(slot) = style_slot(index) {
        return Ok(u64::from(window_style_of(state, window_handle, slot)));
    }
    if let Some(window_proc) = guest_window_proc(state, window_handle, index) {
        return Ok(*window_proc);
    }

    Ok(state
        .window_state()
        .window_long_ptr_values
        .iter()
        .find(|(stored_window, stored_index, _)| {
            *stored_window == window_handle && *stored_index == index
        })
        .map_or(0, |(_, _, value)| *value))
}

/// Store `new_value` for `(window_handle, index)`; returns the previous value.
pub(crate) fn set_window_long_ptr_value(
    window_handle: u64,
    index_raw: u64,
    new_value: u64,
    state: &mut WinApiState,
    api_name: &str,
) -> Result<u64> {
    let index = window_long_ptr_index(index_raw, api_name)?;

    // A style write lands on the window record — the value the presenter
    // mirrors and the next `GetWindowLong` reads back. This is the guest's
    // "my frame changed" signal (`SDL_SetWindowBordered`, entering fullscreen).
    if let Some(slot) = style_slot(index) {
        let new_style = u32::try_from(new_value & u64::from(u32::MAX))
            .with_context(|| format!("{api_name} style does not fit in u32"))?;
        let previous = window_style_of(state, window_handle, slot);
        let mut found = false;
        if let Some(window) = state
            .window_state()
            .windows
            .iter_mut()
            .find(|window| window.handle == crate::handles::Hwnd::from(window_handle))
        {
            found = true;
            match slot {
                StyleSlot::Style => window.style = new_style,
                StyleSlot::Extended => window.extended_style = new_style,
            }
        }
        if !found {
            return Ok(0);
        }
        // The projection carries the style bits, so the host sees the new frame.
        state.window_state().touch_window_mirror();
        tracing::debug!(
            window_handle,
            api_name,
            index,
            previous,
            new_style,
            decorated = new_style & WS_CAPTION != 0,
            resizable = new_style & WS_THICKFRAME != 0,
            "window style set"
        );
        return Ok(u64::from(previous));
    }
    if let Some(window_proc) = guest_window_proc(state, window_handle, index) {
        return Ok(std::mem::replace(window_proc, new_value));
    }

    if index == window_long_ptr_index(GWLP_HWNDPARENT, api_name)? {
        crate::present::peer_windows::set_owner(window_handle, new_value);
    }
    let previous_value = state
        .window_state()
        .window_long_ptr_values
        .iter()
        .find(|(stored_window, stored_index, _)| {
            *stored_window == window_handle && *stored_index == index
        })
        .map_or(0, |(_, _, value)| *value);

    if let Some(entry) = state.window_state().window_long_ptr_values.iter_mut().find(
        |(stored_window, stored_index, _)| {
            *stored_window == window_handle && *stored_index == index
        },
    ) {
        entry.2 = new_value;
    } else {
        state
            .window_state()
            .window_long_ptr_values
            .push((window_handle, index, new_value));
    }

    Ok(previous_value)
}

pub(crate) fn write_message_structure(
    engine: &mut dyn wie_cpu::CpuEngine,
    message_address: u64,
    message: &QueuedWindowMessage,
) -> Result<()> {
    // One shared-lock borrow instead of eight per-field exclusive writes. The
    // view starts zeroed, so the Win64 padding (bytes 12..16) and the private
    // lPrivate slot (bytes 44..48) read as zero — exactly the bytes the old
    // per-field path cleared explicitly.
    with_typed_write::<Msg, _, _>(engine, message_address, |msg| {
        msg.hwnd = message.window_handle.as_u64();
        msg.message = message.message;
        msg.wparam = message.word_parameter;
        msg.lparam = message.long_parameter;
        msg.time = message.time;
        msg.pt_x = message.point_x;
        msg.pt_y = message.point_y;
        Ok(())
    })
    .context("failed to write MSG structure")
}

/// Neutral default message handler used by several USER32 `Def*Proc` APIs.
pub(crate) fn allocate_menu_handle(state: &mut WinApiState) -> Result<u64> {
    let handle = state.window_state().next_menu_handle.as_u64();
    state.window_state().next_menu_handle = crate::handles::Hmenu::from(
        state
            .window_state()
            .next_menu_handle
            .as_u64()
            .checked_add(1)
            .context("menu handle allocator overflow")?,
    );
    Ok(handle)
}

///
/// Accepts the call and returns `nPos` (or `nMax` if position is absent) so
/// scroll-range setup during level-editor open does not abort the guest.
pub(crate) fn register_window_class(
    state: &mut WinApiState,
    mut record: WindowClassRecord,
) -> Result<u64> {
    if record.class_name.is_empty() || record.window_proc == 0 {
        return Ok(0);
    }

    if let Some(existing) = state.window_state().window_classes.iter().find(|existing| {
        existing.class_name.eq_ignore_ascii_case(&record.class_name)
            && existing.unicode == record.unicode
    }) {
        return Ok(u64::from(existing.atom));
    }

    let atom = state.window_state().next_window_class_atom;

    if atom == 0 {
        return Ok(0);
    }

    state.window_state().next_window_class_atom = state
        .window_state()
        .next_window_class_atom
        .checked_add(1)
        .context("window class atom overflow")?;

    record.atom = atom;
    state.window_state().window_classes.push(record);

    Ok(u64::from(atom))
}

#[derive(Debug)]
pub(crate) struct CreateWindowRequest {
    pub(crate) class_identifier: WindowClassIdentifier,
    pub(crate) title: String,
    pub(crate) style: u32,
    pub(crate) extended_style: u32,
    pub(crate) parent_handle: u64,
    pub(crate) menu_handle: u64,
    pub(crate) instance_handle: u64,
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) width: i32,
    pub(crate) height: i32,
}

#[derive(Debug)]
pub(crate) enum WindowClassIdentifier {
    Atom(u16),
    Name(String),
}

pub(crate) fn read_window_class_identifier_a(
    engine: &mut dyn wie_cpu::CpuEngine,
    value: u64,
) -> Result<WindowClassIdentifier> {
    if value == 0 {
        return Ok(WindowClassIdentifier::Name(String::new()));
    }

    if let Ok(atom) = u16::try_from(value) {
        return Ok(WindowClassIdentifier::Atom(atom));
    }

    let name = read_guest_ansi_lossy(engine, value, 256)
        .context("failed to read ANSI window class name")?;

    Ok(WindowClassIdentifier::Name(name))
}

pub(crate) fn read_window_class_identifier_w(
    engine: &mut dyn wie_cpu::CpuEngine,
    value: u64,
) -> Result<WindowClassIdentifier> {
    if value == 0 {
        return Ok(WindowClassIdentifier::Name(String::new()));
    }

    if let Ok(atom) = u16::try_from(value) {
        return Ok(WindowClassIdentifier::Atom(atom));
    }

    let name = read_guest_utf16_lossy(engine, value, 256)
        .context("failed to read Unicode window class name")?;

    Ok(WindowClassIdentifier::Name(name))
}

pub(crate) fn window_class_identifier_matches(
    record: &WindowClassRecord,
    identifier: &WindowClassIdentifier,
) -> bool {
    match identifier {
        WindowClassIdentifier::Atom(atom) => record.atom == *atom,

        WindowClassIdentifier::Name(name) => record.class_name.eq_ignore_ascii_case(name),
    }
}

pub(crate) fn find_window_class<'a>(
    state: &'a WinApiState,
    identifier: &WindowClassIdentifier,
    unicode: bool,
) -> Option<&'a WindowClassRecord> {
    let window_state = state.try_window_state()?;
    window_state
        .window_classes
        .iter()
        .find(|record| {
            record.unicode == unicode && window_class_identifier_matches(record, identifier)
        })
        .or_else(|| {
            window_state
                .window_classes
                .iter()
                .find(|record| window_class_identifier_matches(record, identifier))
        })
}

pub(crate) fn create_window_record(
    state: &mut WinApiState,
    request: CreateWindowRequest,
    unicode: bool,
) -> Result<(u64, u64, bool)> {
    let registered_class = find_window_class(state, &request.class_identifier, unicode).cloned();

    let handle = state.window_state().next_window_handle.as_u64();

    if handle == 0 {
        return Ok((0, 0, unicode));
    }

    state.window_state().next_window_handle = crate::handles::Hwnd::from(
        state
            .window_state()
            .next_window_handle
            .as_u64()
            .checked_add(1)
            .context("fake window handle overflow")?,
    );

    // Built-in control classes (BUTTON/STATIC/EDIT/LISTBOX/COMBOBOX) resolve
    // by ordinal or name and get a host-side WndProc (dispatch_control_proc).
    let control_kind = controls::ControlClassKind::from_identifier(&request.class_identifier);

    let (class_atom, class_name, window_proc, class_unicode) =
        if let Some(window_class) = registered_class.as_ref() {
            (
                window_class.atom,
                window_class.class_name.clone(),
                window_class.window_proc,
                window_class.unicode,
            )
        } else {
            let class_name = match &request.class_identifier {
                WindowClassIdentifier::Atom(atom) => format!("#{atom}"),

                WindowClassIdentifier::Name(name) => name.clone(),
            };

            /*
             * Classes supplied by USER32, COMCTL32 and other system
             * components are not registered by the guest application.
             * They still receive runtime-owned HWND records, but have no
             * guest WndProc callback.
             */
            (0, class_name, 0, unicode)
        };

    // A window created visible starts invalidated, so the first empty GetMessage
    // paints it.
    let visible = request.style & WS_VISIBLE != 0;

    if let Some(kind) = control_kind {
        tracing::debug!(
            target: "wiegui",
            kind = ?kind,
            hwnd = handle,
            class = %class_name,
            title = %request.title,
            x = request.x,
            y = request.y,
            width = request.width,
            height = request.height,
            "control created"
        );
    } else {
        tracing::info!(
            target: "wiegui",
            hwnd = handle,
            class = %class_name,
            title = %request.title,
            x = request.x,
            y = request.y,
            width = request.width,
            height = request.height,
            "window created"
        );
    }

    // A top-level window created without an explicit hMenu inherits its
    // registered class's lpszMenuName menu (notepad's pattern); child
    // windows never carry a menu.
    let menu_handle = if request.style & WS_CHILD != 0 {
        request.menu_handle
    } else {
        menu::resolve_class_menu(state, request.menu_handle, registered_class.as_ref())?
    };

    // The window belongs to the creating thread's message queue for the rest
    // of its life: `PostMessage(hwnd)` routes there. `current_tid()` is the
    // ACTIVE thread because every window is created inside a host API stop.
    let owner_tid = state.kernel.threads.current_tid();
    let owner_inbox = state.kernel.sync.wake_hub.inbox_for(owner_tid);
    let mut flags = WindowFlags::default();
    if visible && control_kind.is_none() {
        flags.insert(WindowFlags::ERASE_BACKGROUND);
    }
    let link = crate::present::peer_windows::Link {
        channel: std::sync::Arc::clone(&state.present().channel),
        queue: std::sync::Arc::clone(&state.message_queue),
    };
    crate::present::peer_windows::register(handle, state.process.process_id, owner_tid, link);
    state.window_state().windows.push(WindowRecord {
        scroll_bars: Default::default(),
        handle: crate::handles::Hwnd::from(handle),
        class_atom,
        class_name,
        window_proc,
        unicode: class_unicode,
        title: request.title.clone(),
        style: request.style,
        extended_style: request.extended_style,
        parent_handle: crate::handles::Hwnd::from(request.parent_handle),
        owner_tid,
        menu_handle,
        instance_handle: request.instance_handle,
        x: request.x,
        y: request.y,
        width: request.width,
        height: request.height,
        visible,
        flags,
        invalidated: visible,
        owner_inbox,
        mouse_tracking: false,
        client_rect: (0, 0, 0, 0),
        control_kind,
        control_text: request.title,
        font_handle: crate::handles::Hfont::NULL,
        dialog_proc: 0,
        dialog_unicode: false,
        subclass_original_wndproc: 0,
        restore_rect: None,
    });
    state.window_state().touch_window_mirror();
    // Mirror the owner into the message queue's routing index so a HOST post
    // (which locks only the queue, never this state) still reaches the right
    // thread. Guest-side routing reads `WindowRecord::owner_tid` directly.
    state
        .lock_message_queue()
        .queues
        .register_window_owner(handle, owner_tid);

    if control_kind == Some(controls::ControlClassKind::ComboBox) {
        controls::create_combo_parts(state, handle, class_unicode)?;
    }
    Ok((handle, window_proc, class_unicode))
}

pub(crate) fn create_mdi_child_from_struct(
    engine: &mut dyn wie_cpu::CpuEngine,
    state: &mut WinApiState,
    create_struct_va: u64,
    unicode: bool,
) -> Result<u64> {
    if create_struct_va == 0 {
        return Ok(0);
    }

    // MDICREATESTRUCTA/W on Win64:
    // +0x00 szClass
    // +0x08 szTitle
    // +0x10 hOwner
    // +0x18 x
    // +0x1c y
    // +0x20 cx
    // +0x24 cy
    // +0x28 style
    // +0x30 lParam
    let class_va =
        read_u64(engine, create_struct_va).context("failed to read MDICREATESTRUCT.szClass")?;
    let title_va = read_u64(
        engine,
        checked_address(create_struct_va, 8, "MDICREATESTRUCT.szTitle"),
    )?;
    let owner = read_u64(
        engine,
        checked_address(create_struct_va, 16, "MDICREATESTRUCT.hOwner"),
    )?;
    let x = read_i32(
        engine,
        checked_address(create_struct_va, 24, "MDICREATESTRUCT.x"),
    )?;
    let y = read_i32(
        engine,
        checked_address(create_struct_va, 28, "MDICREATESTRUCT.y"),
    )?;
    let cx = read_i32(
        engine,
        checked_address(create_struct_va, 32, "MDICREATESTRUCT.cx"),
    )?;
    let cy = read_i32(
        engine,
        checked_address(create_struct_va, 36, "MDICREATESTRUCT.cy"),
    )?;
    let style = read_u32(
        engine,
        checked_address(create_struct_va, 40, "MDICREATESTRUCT.style"),
    )?;

    let class_identifier = if unicode {
        read_window_class_identifier_w(engine, class_va)?
    } else {
        read_window_class_identifier_a(engine, class_va)?
    };

    let title = if title_va == 0 {
        String::new()
    } else if unicode {
        read_guest_utf16_lossy(engine, title_va, 512)?
    } else {
        read_guest_ansi_lossy(engine, title_va, 512)?
    };

    let (handle, _window_proc, _class_unicode) = create_window_record(
        state,
        CreateWindowRequest {
            class_identifier,
            title,
            style,
            extended_style: 0,
            parent_handle: 0,
            menu_handle: 0,
            instance_handle: owner,
            x,
            y,
            width: cx,
            height: cy,
        },
        unicode,
    )?;

    Ok(handle)
}

pub(crate) fn is_known_window(state: &mut WinApiState, handle: u64) -> bool {
    if handle == 0 {
        return false;
    }
    handle == FAKE_WINDOW_HANDLE
        || handle == FAKE_DESKTOP_WINDOW_HANDLE
        || find_window(state, handle).is_some()
        || state.window_state().active_window_handle == crate::handles::Hwnd::from(handle)
        || state.window_state().foreground_window_handle == crate::handles::Hwnd::from(handle)
}

/// The `user32.dll` soft export census — the single list behind
/// [`crate::is_winapi_implemented`] and `names::SOFT_EXPORT_CENSUS`.
///
/// Declared beside the arms it describes, so a name is added in one file.
/// `dispatch_table::census_tests` proves every row here has a dispatch arm.
///
/// Not table-driven: `dispatch_user32_extra` delegates to the `enum_caret`,
/// `clipboard`, `raw_input` and `dde` sub-dispatchers before its own arms, so
/// those arms are only part of the accepted set.
pub(crate) const EXPORTS: &[&str] = &[
    "addclipboardformatlistener",
    "aredpiawarenesscontextsequal",
    "attachthreadinput",
    "bringwindowtotop",
    "changedisplaysettingsexw",
    "closedesktop",
    "closewindowstation",
    "checkdlgbutton",
    "checkradiobutton",
    "charlowera",
    "charlowerbuffw",
    "charlowerw",
    "charnexta",
    "charnextw",
    "charnextexa",
    "charpreva",
    "charprevexa",
    "charupperbuffw",
    "charupperw",
    "copyimage",
    "createcaret",
    "createdesktopa",
    "createdesktopw",
    "createiconfromresource",
    "createiconindirect",
    "createwindowstationa",
    "createwindowstationw",
    "ddeclienttransaction",
    "ddecmpstringhandles",
    "ddeconnect",
    "ddecreatedatahandle",
    "ddecreatestringhandlea",
    "ddecreatestringhandlew",
    "ddedisconnect",
    "ddefreedatahandle",
    "ddefreestringhandle",
    "ddegetlasterror",
    "ddeinitializea",
    "ddeinitializew",
    "ddenameservice",
    "ddequerystringa",
    "ddequerystringw",
    "ddeuninitialize",
    "defrawinputproc",
    "destroycaret",
    "destroycursor",
    "dialogboxindirectparama",
    "dialogboxindirectparamw",
    "dialogboxparamw",
    "drawedge",
    "drawicon",
    "drawicona",
    "drawiconex",
    "drawiconw",
    "copyacceleratortablew",
    "evaluateproximitytopolygon",
    "evaluateproximitytorect",
    "loadkeyboardlayoutw",
    "enumchildwindows",
    "enumdisplaysettingsa",
    "enumdisplaysettingsexw",
    "enumdisplaysettingsw",
    "enumwindows",
    "findwindowa",
    "findwindoww",
    "flashwindow",
    "flashwindowex",
    "getancestor",
    "getawarenessfromdpiawarenesscontext",
    "getdpifromdpiawarenesscontext",
    "getcaretpos",
    "getclassinfoa",
    "getclassinfoexa",
    "getclassinfoexw",
    "getclassinfow",
    "realgetwindowclassa",
    "realgetwindowclassw",
    "getclipboardsequencenumber",
    "getdisplayconfigbuffersizes",
    "getdpiforsystem",
    "getdpiformonitorinternal",
    "getprocessdpiawarenessinternal",
    "getdoubleclicktime",
    "getkeyboardlayout",
    "activatekeyboardlayout",
    "getkeyboardlayoutlist",
    "getmessageextrainfo",
    "getmessagetime",
    "getpropa",
    "getpropw",
    "getprocesswindowstation",
    "getthreaddesktop",
    "getuserobjectinformationw",
    "setuserobjectinformationa",
    "setuserobjectinformationw",
    "getrawinputbuffer",
    "getrawinputdata",
    "getrawinputdeviceinfoa",
    "getrawinputdeviceinfow",
    "getrawinputdevicelist",
    "getregisteredrawinputdevices",
    "getsubmenu",
    "getthreaddpiawarenesscontext",
    "getupdaterect",
    "getwindowdpiawarenesscontext",
    "getwindowinfo",
    "getwindowlonga",
    "getwindowlongw",
    "hidecaret",
    "insertmenuitema",
    "insertmenuitemw",
    "intersectrect",
    "ischaralphaw",
    "isdlgbuttonchecked",
    "isvaliddpiawarenesscontext",
    "iswindowunicode",
    "keybd_event",
    "mapwindowpoints",
    "mapvirtualkeyw",
    "monitorfromrect",
    "msgwaitformultipleobjects",
    "msgwaitformultipleobjectsex",
    "postthreadmessagew",
    "ptinrect",
    "querydisplayconfig",
    "registerdevicenotificationw",
    "registerhotkey",
    "registerpowersettingnotification",
    "registerrawinputdevices",
    "registersuspendresumenotification",
    "registeruserapihook",
    "removeclipboardformatlistener",
    "removepropa",
    "removepropw",
    "setcaretpos",
    "setcoalescabletimer",
    "setcursorpos",
    "setlayeredwindowattributes",
    "setprocessdefaultlayout",
    "setprocessdpiawarenesscontext",
    "setprocessdpiawarenessinternal",
    "senddlgitemmessagea",
    "setpropa",
    "setpropw",
    "setsyscolors",
    "setthreaddpiawarenesscontext",
    "setprocesswindowstation",
    "setthreaddesktop",
    "setwindowrgn",
    "showcaret",
    "systemparametersinfoa",
    "systemparametersinfofordpi",
    "systemparametersinfow",
    "tounicode",
    "toascii",
    "createcursor",
    "createicon",
    "createacceleratortablea",
    "createacceleratortablew",
    "begindeferwindowpos",
    "deferwindowpos",
    "enddeferwindowpos",
    "showwindowasync",
    "invalidatergn",
    "vkkeyscana",
    "vkkeyscanw",
    "vkkeyscanexa",
    "vkkeyscanexw",
    "getclipboardviewer",
    "getinputstate",
    "ishungappwindow",
    "setclipboardviewer",
    "changeclipboardchain",
    "trackpopupmenuex",
    "unionrect",
    "unregisterdevicenotification",
    "unregisterpowersettingnotification",
    "unregistersuspendresumenotification",
    "unregisteruserapihook",
    "unregisterhotkey",
    "waitforinputidle",
    "windowfromdc",
    "winhelpw",
    "wsprintfa",
    "wsprintfw",
    // The delay-loaded USER32 surface: the exports `VSCodium.exe` (Chromium)
    // resolves through `__delayLoadHelper2` -> `GetProcAddress` at startup. A
    // name missing here is a lookup that answers `ERROR_PROC_NOT_FOUND` and
    // aborts the guest, so this block exists as one list a reader can compare
    // against the delay-import directory.
    "allowsetforegroundwindow",
    "changewindowmessagefilter",
    "changewindowmessagefilterex",
    "childwindowfrompointex",
    "charuppera",
    "closeclipboard",
    "closetouchinputhandle",
    "copyicon",
    "displayconfiggetdeviceinfo",
    "drawfocusrect",
    "drawframecontrol",
    "emptyclipboard",
    "enumclipboardformats",
    "enumthreadwindows",
    "equalrect",
    "findwindowexw",
    "framerect",
    "getcaretblinktime",
    "getclipboarddata",
    "getclipboardformatnamew",
    "getcursorinfo",
    "getguiresources",
    "geticoninfo",
    "getkeyboardlayoutnamew",
    "getkeyboardlayoutnamea",
    "getlastinputinfo",
    "getlayeredwindowattributes",
    "getmessagepos",
    "getpointerdevice",
    "getpointerdevices",
    "getpointerpeninfo",
    "getpointertype",
    "getqueuestatus",
    "getwindowrgn",
    "invertrect",
    "isrectempty",
    "iswindowarranged",
    "mapvirtualkeyexw",
    "messagebeep",
    "notifywinevent",
    "offsetrect",
    "openclipboard",
    "openinputdesktop",
    "printwindow",
    "registerclipboardformatw",
    "registerpointerdevicenotifications",
    "sendinput",
    "sendmessagetimeoutw",
    "setclipboarddata",
    "setmenudefaultitem",
    "setparent",
    "setrectempty",
    "setwindowdisplayaffinity",
    "setwineventhook",
    "tounicodeex",
    "unhookwinevent",
    "updatelayeredwindow",
    "updatelayeredwindowindirect",
    "windowfrompoint",
    // Touch and pointer input (Qt resolves them at startup) and two opt-ins.
    "enablenonclientdpiscaling",
    "getpointerdevicerects",
    "getpointerframetouchinfo",
    "getpointerframetouchinfohistory",
    "getpointerinfo",
    "getpointerpeninfohistory",
    "istouchwindow",
    "registertouchwindow",
    "setdisplayautorotationpreferences",
    "skippointerframemessages",
    "unregistertouchwindow",
    "createiconfromresourceex",
    "disableprocesswindowsghosting",
    "drawtextexw",
    "enablemouseinpointer",
    "getclasslongw",
    "getmenubarinfo",
    "getmenuitemcount",
    "getmenuitemrect",
    "getmenustringa",
    "getmenustringw",
    "getpointercursorid",
    "getpointerinfohistory",
    "getpointertouchinfo",
    "getpointertouchinfohistory",
    "gettouchinputinfo",
    "ismouseinpointerenabled",
    "isprocessdpiaware",
    "logicaltophysicalpointforpermonitordpi",
    "mapvirtualkeyexa",
    "physicaltologicalpointforpermonitordpi",
    "setclasslongw",
    "setmenuinfo",
    "setwindowshookexa",
    "showownedpopups",
    "countclipboardformats",
    "getclipboardowner",
    "getopenclipboardwindow",
];

/// Soft dispatch for USER32 exports beyond the dense table (enumeration,
/// caret, icon helpers, char/format helpers). String path only — hot APIs
/// stay dense.
pub(crate) fn soft_handler(name: &str) -> Option<crate::soft_dispatch::SoftHandler> {
    let part = enum_caret::soft_handler(name)
        .or_else(|| crate::clipboard::soft_handler(name))
        .or_else(|| raw_input::soft_handler(name))
        .or_else(|| dde::soft_handler(name));
    if part.is_some() {
        return part;
    }
    let handler: crate::soft_dispatch::SoftHandler = match name.to_ascii_lowercase().as_str() {
        "aredpiawarenesscontextsequal" => stubs::handle_are_dpi_awareness_contexts_equal,

        "attachthreadinput" => stubs::handle_attach_thread_input,

        "bringwindowtotop" => stubs::handle_bring_window_to_top,

        "changedisplaysettingsexw" => stubs::handle_change_display_settings_ex_w,

        "checkdlgbutton" => dialog::handle_check_dlg_button,

        "checkradiobutton" => dialog::handle_check_radio_button,

        "copyimage" => icons::handle_copy_image,

        "createiconfromresource" => icons::handle_create_icon_from_resource,

        "createdesktopa" | "createdesktopw" => stubs::handle_create_desktop,

        "createwindowstationa" | "createwindowstationw" => stubs::handle_create_window_station,

        "closedesktop" => stubs::handle_close_desktop,

        "closewindowstation" => stubs::handle_close_window_station,

        "setprocesswindowstation" => stubs::handle_set_process_window_station,

        "setthreaddesktop" => stubs::handle_set_thread_desktop,

        "createiconindirect" => icons::handle_create_icon_indirect,

        "dialogboxindirectparama" => dialog::handle_dialog_box_indirect_param_a,

        "dialogboxindirectparamw" => dialog::handle_dialog_box_indirect_param_w,

        "destroycursor" => icons::handle_destroy_icon,

        "drawedge" => draw::handle_draw_edge,

        "enumdisplaysettingsa" => stubs::handle_enum_display_settings_a,

        "enumdisplaysettingsexw" => stubs::handle_enum_display_settings_ex_w,

        "enumdisplaysettingsw" => stubs::handle_enum_display_settings_w,

        "flashwindow" => crate::desktop::handle_flash_window,
        "flashwindowex" => crate::desktop::handle_flash_window_ex,

        "getancestor" => window::handle_get_ancestor,

        "getclassinfoexw" => stubs::handle_get_class_info_ex_w,

        "getclassinfow" => stubs::handle_get_class_info_w,

        "getclassinfoexa" => stubs::handle_get_class_info_ex_a,

        "getclassinfoa" => stubs::handle_get_class_info_a,

        // The class a superclassed system control derives from; WIE models no
        // superclassing, so a window's own class is the answer.
        "realgetwindowclassa" => {
            |ctx| window::handle_get_class_name(ctx, "RealGetWindowClassA", false)
        }

        "realgetwindowclassw" => {
            |ctx| window::handle_get_class_name(ctx, "RealGetWindowClassW", true)
        }

        "getdoubleclicktime" => stubs::handle_get_double_click_time,

        "getdisplayconfigbuffersizes" => display::handle_get_display_config_buffer_sizes,

        "getdpiforsystem" => stubs::handle_get_dpi_for_system,

        "getdpiformonitorinternal" => stubs::handle_get_dpi_for_monitor_internal,

        "getprocessdpiawarenessinternal" => stubs::handle_get_process_dpi_awareness_internal,

        "setprocessdpiawarenessinternal" => stubs::handle_set_process_dpi_awareness_internal,

        "mapwindowpoints" => stubs::handle_map_window_points,

        "registeruserapihook" => stubs::handle_register_user_api_hook,

        "unregisterpowersettingnotification" => stubs::handle_unregister_power_setting_notification,

        "unregisteruserapihook" => stubs::handle_unregister_user_api_hook,

        "setsyscolors" => stubs::handle_set_sys_colors,

        "setthreaddpiawarenesscontext" => stubs::handle_set_thread_dpi_awareness_context,

        "getkeyboardlayout" | "loadkeyboardlayoutw" => stubs::handle_get_keyboard_layout,

        "copyacceleratortablew" | "evaluateproximitytopolygon" | "evaluateproximitytorect" => {
            |ctx| ctx.finish(0)
        }

        "activatekeyboardlayout" => stubs::handle_activate_keyboard_layout,

        // Every window carries the creating thread's context, and every
        // thread has the same one.
        "getthreaddpiawarenesscontext" | "getwindowdpiawarenesscontext" => {
            stubs::handle_get_thread_dpi_awareness_context
        }

        "getawarenessfromdpiawarenesscontext" => {
            stubs::handle_get_awareness_from_dpi_awareness_context
        }

        "getdpifromdpiawarenesscontext" => stubs::handle_get_dpi_from_dpi_awareness_context,

        "getkeyboardlayoutlist" => stubs::handle_get_keyboard_layout_list,

        "getmessageextrainfo" => stubs::handle_get_message_extra_info,

        "getmessagetime" => stubs::handle_get_message_time,

        "getpropa" => stubs::handle_get_prop_a,

        "getpropw" => stubs::handle_get_prop_w,

        "getprocesswindowstation" => stubs::handle_get_process_window_station,

        "getthreaddesktop" => stubs::handle_get_thread_desktop,

        "setuserobjectinformationa" | "setuserobjectinformationw" => {
            stubs::handle_set_user_object_information
        }
        "getuserobjectinformationw" => stubs::handle_get_user_object_information_w,

        "getsubmenu" => menu::handle_get_sub_menu,

        "getupdaterect" => stubs::handle_get_update_rect,

        "getwindowinfo" => window::handle_get_window_info,

        "getwindowlonga" => stubs::handle_get_window_long_a,

        "getwindowlongw" => stubs::handle_get_window_long_w,

        "insertmenuitema" => menu::handle_insert_menu_item_a,

        "insertmenuitemw" => menu::handle_insert_menu_item_w,

        "intersectrect" => stubs::handle_intersect_rect,

        "isdlgbuttonchecked" => dialog::handle_is_dlg_button_checked,

        "isvaliddpiawarenesscontext" => stubs::handle_is_valid_dpi_awareness_context,

        "iswindowunicode" => window::handle_is_window_unicode,

        "keybd_event" => stubs::handle_keybd_event,

        "mapvirtualkeyw" => stubs::handle_map_virtual_key_w,

        "monitorfromrect" => display::handle_monitor_from_rect,

        "msgwaitformultipleobjects" => stubs::handle_msg_wait_for_multiple_objects,

        "msgwaitformultipleobjectsex" => stubs::handle_msg_wait_for_multiple_objects_ex,

        "postthreadmessagew" => stubs::handle_post_thread_message_w,

        "ptinrect" => stubs::handle_pt_in_rect,

        "querydisplayconfig" => display::handle_query_display_config,

        "registerdevicenotificationw" => stubs::handle_register_device_notification_w,

        "registerhotkey" => stubs::handle_register_hot_key,

        "registerpowersettingnotification" => stubs::handle_register_power_setting_notification,

        "registersuspendresumenotification" => stubs::handle_register_suspend_resume_notification,

        "removepropa" => stubs::handle_remove_prop_a,

        "removepropw" => stubs::handle_remove_prop_w,

        // SetTimer plus a coalescing tolerance (the fifth argument), which
        // only lets Windows delay the tick; firing on time is within it.
        "setcoalescabletimer" => handle_set_timer,

        "istouchwindow" => stubs::handle_is_touch_window,

        "registertouchwindow"
        | "unregistertouchwindow"
        | "skippointerframemessages"
        | "enablenonclientdpiscaling"
        | "setdisplayautorotationpreferences" => stubs::handle_accept_true,

        "getpointerinfo"
        | "getpointerinfohistory"
        | "getpointercursorid"
        | "getpointertouchinfo"
        | "getpointertouchinfohistory"
        | "gettouchinputinfo"
        | "getpointerframetouchinfo"
        | "getpointerframetouchinfohistory"
        | "getpointerpeninfohistory"
        | "getpointerdevicerects" => stubs::handle_get_pointer_no_pointer,

        "setcursorpos" => stubs::handle_set_cursor_pos,

        "setlayeredwindowattributes" => stubs::handle_set_layered_window_attributes,

        "senddlgitemmessagea" => dialog::handle_send_dlg_item_message_a,

        "setprocessdpiawarenesscontext" => stubs::handle_set_process_dpi_awareness_context,

        "setpropa" => stubs::handle_set_prop_a,

        "setpropw" => stubs::handle_set_prop_w,

        "setwindowrgn" => stubs::handle_set_window_rgn,

        "systemparametersinfoa" => stubs::handle_system_parameters_info_a,

        "systemparametersinfofordpi" => stubs::handle_system_parameters_info_for_dpi,

        "systemparametersinfow" => stubs::handle_system_parameters_info_w,

        "tounicode" => input::handle_to_unicode,
        "toascii" => input::handle_to_ascii,
        "createcursor" => icons::handle_create_cursor,

        "createicon" => icons::handle_create_icon,

        "createacceleratortablea" | "createacceleratortablew" => {
            accel::handle_create_accelerator_table
        }

        // The batch needs no record: every `DeferWindowPos` moves its window.
        "begindeferwindowpos" | "enddeferwindowpos" => |ctx| ctx.finish(1),

        "deferwindowpos" => window::handle_defer_window_pos,

        "showwindowasync" => window::handle_show_window,

        // The whole window, as for a rectangle: no partial regions are tracked.
        "invalidatergn" => window::handle_invalidate_rect,

        "vkkeyscana" | "vkkeyscanw" | "vkkeyscanexa" | "vkkeyscanexw" => input::handle_vk_key_scan,

        "getclipboardviewer" => input::handle_answer_zero,

        "getinputstate" => stubs::handle_get_input_state,
        // No window hangs, and nobody else watches the clipboard.
        "ishungappwindow" | "setclipboardviewer" | "changeclipboardchain" => {
            input::handle_answer_zero
        }

        "trackpopupmenuex" => popup_menu::handle_track_popup_menu_ex,

        "unionrect" => rect::handle_union_rect,

        "unregisterdevicenotification" => stubs::handle_unregister_device_notification,

        "unregistersuspendresumenotification" => {
            stubs::handle_unregister_suspend_resume_notification
        }

        "unregisterhotkey" => stubs::handle_unregister_hot_key,

        "waitforinputidle" => stubs::handle_wait_for_input_idle,

        "windowfromdc" => dc::handle_window_from_dc,

        // The delay-loaded USER32 surface (see the `EXPORTS` block above): the
        // names `CharUpperA`, `FindWindowExW` and the classic clipboard family
        // are NOT here — `charfmt`, `enum_caret` and `clipboard` are consulted
        // before this match and already own them.
        "allowsetforegroundwindow" => stubs::handle_allow_set_foreground_window,

        // There is no UIPI to filter for, so both forms succeed unchanged.
        "changewindowmessagefilter" | "changewindowmessagefilterex" => {
            stubs::handle_change_window_message_filter_ex
        }

        "closetouchinputhandle" => stubs::handle_close_touch_input_handle,

        "copyicon" => icons::handle_copy_icon,

        "displayconfiggetdeviceinfo" => stubs::handle_display_config_get_device_info,

        "drawfocusrect" => stubs::handle_draw_focus_rect,

        "drawframecontrol" => stubs::handle_draw_frame_control,

        "enumthreadwindows" => stubs::handle_enum_thread_windows,

        "equalrect" => rect::handle_equal_rect,

        "framerect" => draw::handle_frame_rect,

        "getcaretblinktime" => stubs::handle_get_caret_blink_time,

        "getcursorinfo" => stubs::handle_get_cursor_info,

        "getguiresources" => stubs::handle_get_gui_resources,

        "geticoninfo" => icons::handle_get_icon_info,

        "getkeyboardlayoutnamew" => stubs::handle_get_keyboard_layout_name_w,

        "getkeyboardlayoutnamea" => stubs::handle_get_keyboard_layout_name_a,

        "getlastinputinfo" => stubs::handle_get_last_input_info,

        "getlayeredwindowattributes" => stubs::handle_get_layered_window_attributes,

        "getmessagepos" => stubs::handle_get_message_pos,

        "getpointerdevice" => stubs::handle_get_pointer_device,

        "getpointerdevices" => stubs::handle_get_pointer_devices,

        "getpointerpeninfo" => stubs::handle_get_pointer_pen_info,

        "getpointertype" => stubs::handle_get_pointer_type,

        "getqueuestatus" => stubs::handle_get_queue_status,

        "getwindowrgn" => stubs::handle_get_window_rgn,

        "invertrect" => draw::handle_invert_rect,

        "isrectempty" => rect::handle_is_rect_empty,

        "iswindowarranged" => stubs::handle_is_window_arranged,

        "mapvirtualkeyexw" => stubs::handle_map_virtual_key_ex_w,

        "messagebeep" => crate::desktop::handle_message_beep,

        "notifywinevent" => stubs::handle_notify_win_event,

        "offsetrect" => rect::handle_offset_rect,

        "openinputdesktop" => stubs::handle_open_input_desktop,

        "printwindow" => stubs::handle_print_window,

        "registerpointerdevicenotifications" => stubs::handle_register_pointer_device_notifications,

        "sendinput" => stubs::handle_send_input,

        "sendmessagetimeoutw" => stubs::handle_send_message_timeout_w,

        "setmenudefaultitem" => stubs::handle_set_menu_default_item,

        "setparent" => window::handle_set_parent,

        "setrectempty" => rect::handle_set_rect_empty,

        "setwindowdisplayaffinity" => stubs::handle_set_window_display_affinity,

        "setwineventhook" => stubs::handle_set_win_event_hook,

        "tounicodeex" => input::handle_to_unicode,

        "unhookwinevent" => stubs::handle_unhook_win_event,

        "updatelayeredwindow" => stubs::handle_update_layered_window,
        "updatelayeredwindowindirect" => stubs::handle_update_layered_window_indirect,

        "childwindowfrompointex" => stubs::handle_child_window_from_point_ex,
        "windowfrompoint" => stubs::handle_window_from_point,

        // The icon pictures themselves are not kept, as for the older form.
        "createiconfromresourceex" => icons::handle_create_icon_from_resource,

        // Both spellings of a class value share one table.
        "getclasslongw" => window::handle_get_class_long_ptr_w,
        "setclasslongw" => window::handle_set_class_long_ptr_w,

        // WIE greys out no hung window; a point is the same in both scales.
        "disableprocesswindowsghosting"
        | "isprocessdpiaware"
        | "logicaltophysicalpointforpermonitordpi"
        | "physicaltologicalpointforpermonitordpi"
        | "setmenuinfo" => stubs::handle_accept_true,

        // The mouse sends mouse messages, never pointer ones.
        "enablemouseinpointer" => stubs::handle_get_pointer_no_pointer,
        "ismouseinpointerenabled" => input::handle_answer_zero,

        // Its one extra argument holds tab stops and margins.
        "drawtextexw" => crate::gdi32::handle_draw_text_w,

        // macOS shows the menu bar, so it takes no room in the window.
        "getmenubarinfo" | "getmenuitemrect" => input::handle_answer_zero,
        "getmenuitemcount" => menu::handle_get_menu_item_count,
        "getmenustringa" => |ctx| menu::handle_get_menu_string(ctx, false),
        "getmenustringw" => |ctx| menu::handle_get_menu_string(ctx, true),

        "mapvirtualkeyexa" => stubs::handle_map_virtual_key_ex_w,
        "setwindowshookexa" => misc::handle_set_windows_hook_ex_w,
        "showownedpopups" => window::handle_show_owned_popups,

        _ => {
            return charfmt::soft_handler(name)
                .or_else(|| crate::soft_dispatch::find(compat::DISPATCH, name));
        }
    };
    Some(handler)
}

pub fn dispatch_user32_extra(
    ctx: &mut HandlerContext<'_>,
    name: &str,
) -> Result<Option<WinApiHandlerResult>> {
    crate::soft_dispatch::run(ctx, soft_handler(name))
}
