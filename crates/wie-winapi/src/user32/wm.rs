//! Win32 window-message newtype (`WinMsg`) and typed payload decoders.
//!
//! The message VALUE is guest-visible — guests post arbitrary `WM_USER+`
//! values, and `MSG`/`QueuedWindowMessage` store raw `u32`/`u64`. Storage
//! therefore stays raw; the newtype adds exhaustiveness at the dispatch sites
//! that matter (controls, dialogs, DefWindowProc) and the decoders name the
//! bitfield semantics of `wParam`/`lParam` per message instead of hand
//! re-decoding them at every handler.
//!
//! This module is the **single source of truth** for the `WM_*` message
//! values: `user32/mod.rs` and `wie-cli/src/gui/input.rs` derive their `u32`
//! constants from `WinMsg::WM_*` (so host GUI code references the same values
//! as the emulator core).

/// A Win32 window-message value (`u32`).
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WinMsg(u32);

impl WinMsg {
    /// The raw `u32` message value.
    #[must_use]
    pub const fn as_u32(self) -> u32 {
        self.0
    }

    // ── Handled WM_* values (winuser.h) — the only place the literals live ──
    pub const WM_NULL: Self = Self(0x0000);
    pub const WM_CREATE: Self = Self(0x0001);
    pub const WM_DESTROY: Self = Self(0x0002);
    pub const WM_MOVE: Self = Self(0x0003);
    pub const WM_SIZE: Self = Self(0x0005);
    pub const WM_ACTIVATE: Self = Self(0x0006);
    pub const WM_SETFOCUS: Self = Self(0x0007);
    pub const WM_KILLFOCUS: Self = Self(0x0008);
    pub const WM_ENABLE: Self = Self(0x000A);
    pub const WM_SETTEXT: Self = Self(0x000C);
    pub const WM_GETTEXT: Self = Self(0x000D);
    pub const WM_GETTEXTLENGTH: Self = Self(0x000E);
    pub const WM_PAINT: Self = Self(0x000F);
    pub const WM_CLOSE: Self = Self(0x0010);
    pub const WM_QUIT: Self = Self(0x0012);
    pub const WM_ERASEBKGND: Self = Self(0x0014);
    pub const WM_SHOWWINDOW: Self = Self(0x0018);
    pub const WM_SETCURSOR: Self = Self(0x0020);
    pub const WM_GETMINMAXINFO: Self = Self(0x0024);
    /// WM_SETFONT — store the HFONT a window/control draws its text with.
    pub const WM_SETFONT: Self = Self(0x0030);
    /// WM_GETFONT — the stored HFONT (0 when never set).
    pub const WM_GETFONT: Self = Self(0x0031);
    pub const WM_WINDOWPOSCHANGED: Self = Self(0x0047);
    pub const WM_IME_STARTCOMPOSITION: Self = Self(0x010D);
    pub const WM_IME_ENDCOMPOSITION: Self = Self(0x010E);
    pub const WM_IME_COMPOSITION: Self = Self(0x010F);
    pub const WM_RENDERFORMAT: Self = Self(0x0305);
    pub const WM_PRINT: Self = Self(0x0317);
    /// `WM_NOTIFYFORMAT`: a common control asks for the text its notes carry.
    pub const WM_NOTIFYFORMAT: Self = Self(0x0055);
    pub const WM_PRINTCLIENT: Self = Self(0x0318);
    pub const WM_CLIPBOARDUPDATE: Self = Self(0x031D);
    pub const WM_CONTEXTMENU: Self = Self(0x007B);
    pub const WM_NCCREATE: Self = Self(0x0081);
    pub const WM_NCDESTROY: Self = Self(0x0082);
    pub const WM_NCCALCSIZE: Self = Self(0x0083);
    pub const WM_NCHITTEST: Self = Self(0x0084);
    pub const WM_NCLBUTTONDOWN: Self = Self(0x00A1);
    pub const WM_NCLBUTTONDBLCLK: Self = Self(0x00A3);
    pub const WM_GETDLGCODE: Self = Self(0x0087);
    pub const WM_KEYDOWN: Self = Self(0x0100);
    pub const WM_KEYUP: Self = Self(0x0101);
    /// A system setting changed; `lParam` names it.
    pub const WM_SETTINGCHANGE: Self = Self(0x001A);
    /// `wParam` is the colour depth, `lParam` the size of the primary display.
    pub const WM_DISPLAYCHANGE: Self = Self(0x007E);
    pub const WM_CHAR: Self = Self(0x0102);
    pub const WM_DEADCHAR: Self = Self(0x0103);
    pub const WM_SYSKEYDOWN: Self = Self(0x0104);
    pub const WM_SYSKEYUP: Self = Self(0x0105);
    pub const WM_SYSCHAR: Self = Self(0x0106);
    pub const WM_SYSDEADCHAR: Self = Self(0x0107);
    pub const WM_INITDIALOG: Self = Self(0x0110);
    pub const WM_COMMAND: Self = Self(0x0111);
    pub const WM_INITMENU: Self = Self(0x0116);
    pub const WM_INITMENUPOPUP: Self = Self(0x0117);
    pub const WM_SYSCOMMAND: Self = Self(0x0112);
    pub const WM_TIMER: Self = Self(0x0113);
    /// Horizontal scroll-bar notification (wParam = SB_* code in the low word).
    pub const WM_HSCROLL: Self = Self(0x0114);
    /// Vertical scroll-bar notification (wParam = SB_* code in the low word,
    /// thumb position in the high word).
    pub const WM_VSCROLL: Self = Self(0x0115);
    pub const WM_MOUSEMOVE: Self = Self(0x0200);
    pub const WM_LBUTTONDOWN: Self = Self(0x0201);
    pub const WM_LBUTTONUP: Self = Self(0x0202);
    pub const WM_LBUTTONDBLCLK: Self = Self(0x0203);
    pub const WM_RBUTTONDOWN: Self = Self(0x0204);
    pub const WM_RBUTTONUP: Self = Self(0x0205);
    pub const WM_MBUTTONDOWN: Self = Self(0x0207);
    pub const WM_MBUTTONUP: Self = Self(0x0208);
    pub const WM_MOUSEWHEEL: Self = Self(0x020A);
    pub const WM_MOUSEHWHEEL: Self = Self(0x020E);
    pub const WM_MDICREATE: Self = Self(0x0220);
    /// WM_DROPFILES — wParam is the HDROP; lParam is the drop point.
    pub const WM_DROPFILES: Self = Self(0x0233);
    pub const WM_MOUSEHOVER: Self = Self(0x02A1);
    pub const WM_MOUSELEAVE: Self = Self(0x02A3);
    /// WM_INPUT — winuser.h:1173 (`0x00FF`).
    ///
    /// The raw-input delivery message. `wParam` is
    /// `GET_RAWINPUT_CODE_WPARAM` (winuser.h:6294): `RIM_INPUT` for a focused
    /// window, `RIM_INPUTSINK` for a `RIDEV_INPUTSINK` background one.
    /// `lParam` is an opaque `HRAWINPUT` (winuser.h:6291) — a system handle the
    /// guest passes to `GetRawInputData`, never a guest-dereferenceable
    /// pointer. WIE's `WM_INPUT` posts come from
    /// [`crate::user32::raw_input::post_raw_keyboard_event`] /
    /// [`crate::user32::raw_input::post_raw_mouse_event`], which the host GUI
    /// event path calls; the payloads are SYNTHESIZED, not hardware reports.
    pub const WM_INPUT: Self = Self(0x00FF);

    // ── Clipboard edit messages (winuser.h) — sent by the Edit menu's
    // Cut/Copy/Paste/Clear/Undo commands to the focused edit control.
    pub const WM_CUT: Self = Self(0x0300);
    pub const WM_COPY: Self = Self(0x0301);
    pub const WM_PASTE: Self = Self(0x0302);
    pub const WM_CLEAR: Self = Self(0x0303);
    pub const WM_UNDO: Self = Self(0x0304);

    // ── Control messages (winuser.h): EDIT / BUTTON / LISTBOX ──────────
    pub const EM_GETSEL: Self = Self(0x00B0);
    pub const EM_SETSEL: Self = Self(0x00B1);
    /// Undo state (Task 2.6): EM_CANUNDO — whether a snapshot is pending.
    /// winuser.h value 0x00C6 (was mistakenly declared 0x00A6, so a guest's
    /// EM_CANUNDO never matched a dispatch arm and fell through to 0).
    pub const EM_CANUNDO: Self = Self(0x00C6);
    // Multiline EDIT messages (Task 2.1). The line-metric messages operate on
    // the host `String` with `\n` as the internal separator.
    pub const EM_SCROLLCARET: Self = Self(0x00B7);
    pub const EM_GETMODIFY: Self = Self(0x00B8);
    pub const EM_SETMODIFY: Self = Self(0x00B9);
    pub const EM_GETLINECOUNT: Self = Self(0x00BA);
    pub const EM_LINEINDEX: Self = Self(0x00BB);
    pub const EM_SETHANDLE: Self = Self(0x00BC);
    pub const EM_GETHANDLE: Self = Self(0x00BD);
    pub const EM_LINELENGTH: Self = Self(0x00C1);
    pub const EM_REPLACESEL: Self = Self(0x00C2);
    pub const EM_GETLINE: Self = Self(0x00C4);
    pub const EM_LIMITTEXT: Self = Self(0x00C5);
    pub const EM_UNDO: Self = Self(0x00C7);
    pub const EM_LINEFROMCHAR: Self = Self(0x00C9);
    pub const EM_SETTABSTOPS: Self = Self(0x00CB);
    pub const EM_EMPTYUNDOBUFFER: Self = Self(0x00CD);
    pub const EM_GETFIRSTVISIBLELINE: Self = Self(0x00CE);
    pub const EM_GETLIMITTEXT: Self = Self(0x00D5);
    pub const EM_POSFROMCHAR: Self = Self(0x00D6);
    pub const EM_SELECTIONTYPE: Self = Self(0x00E1);
    /// `BM_GETCHECK`: read the button's check state.
    pub const BM_GETCHECK: Self = Self(0x00F0);
    /// `BM_SETCHECK`: write the button's check state.
    pub const BM_SETCHECK: Self = Self(0x00F1);
    pub const BM_GETSTATE: Self = Self(0x00F2);
    pub const BM_SETSTATE: Self = Self(0x00F3);
    pub const BM_CLICK: Self = Self(0x00F5);
    pub const LB_ADDSTRING: Self = Self(0x0180);
    pub const LB_INSERTSTRING: Self = Self(0x0181);
    pub const LB_DELETESTRING: Self = Self(0x0182);
    pub const LB_RESETCONTENT: Self = Self(0x0184);
    pub const LB_SETSEL: Self = Self(0x0185);
    pub const LB_SETCURSEL: Self = Self(0x0186);
    pub const LB_GETSEL: Self = Self(0x0187);
    pub const LB_GETCURSEL: Self = Self(0x0188);
    pub const LB_GETTEXT: Self = Self(0x0189);
    pub const LB_GETTEXTLEN: Self = Self(0x018A);
    pub const LB_GETCOUNT: Self = Self(0x018B);
    pub const LB_SELECTSTRING: Self = Self(0x018C);
    pub const LB_GETTOPINDEX: Self = Self(0x018E);
    pub const LB_FINDSTRING: Self = Self(0x018F);
    pub const LB_GETSELCOUNT: Self = Self(0x0190);
    pub const LB_GETSELITEMS: Self = Self(0x0191);
    pub const LB_SETTABSTOPS: Self = Self(0x0192);
    pub const LB_SETTOPINDEX: Self = Self(0x0197);
    pub const LB_GETITEMRECT: Self = Self(0x0198);
    pub const LB_GETITEMDATA: Self = Self(0x0199);
    pub const LB_SETITEMDATA: Self = Self(0x019A);
    pub const LB_GETCARETINDEX: Self = Self(0x019F);
    pub const LB_SETITEMHEIGHT: Self = Self(0x01A0);
    pub const LB_GETITEMHEIGHT: Self = Self(0x01A1);
    pub const LB_FINDSTRINGEXACT: Self = Self(0x01A2);
    pub const LB_INITSTORAGE: Self = Self(0x01A8);
    pub const LB_ITEMFROMPOINT: Self = Self(0x01A9);

    // ── Control messages (winuser.h): COMBOBOX ─────────────────────────
    // The list half of a combo box answers most of these, see `controls::combobox`.
    pub const CB_GETEDITSEL: Self = Self(0x0140);
    pub const CB_LIMITTEXT: Self = Self(0x0141);
    pub const CB_SETEDITSEL: Self = Self(0x0142);
    pub const CB_ADDSTRING: Self = Self(0x0143);
    pub const CB_DELETESTRING: Self = Self(0x0144);
    pub const CB_GETCOUNT: Self = Self(0x0146);
    pub const CB_GETCURSEL: Self = Self(0x0147);
    pub const CB_GETLBTEXT: Self = Self(0x0148);
    pub const CB_GETLBTEXTLEN: Self = Self(0x0149);
    pub const CB_INSERTSTRING: Self = Self(0x014A);
    pub const CB_RESETCONTENT: Self = Self(0x014B);
    pub const CB_FINDSTRING: Self = Self(0x014C);
    pub const CB_SELECTSTRING: Self = Self(0x014D);
    pub const CB_SETCURSEL: Self = Self(0x014E);
    pub const CB_SHOWDROPDOWN: Self = Self(0x014F);
    pub const CB_GETITEMDATA: Self = Self(0x0150);
    pub const CB_SETITEMDATA: Self = Self(0x0151);
    pub const CB_GETDROPPEDCONTROLRECT: Self = Self(0x0152);
    pub const CB_SETITEMHEIGHT: Self = Self(0x0153);
    pub const CB_GETITEMHEIGHT: Self = Self(0x0154);
    pub const CB_SETEXTENDEDUI: Self = Self(0x0155);
    pub const CB_GETEXTENDEDUI: Self = Self(0x0156);
    pub const CB_GETDROPPEDSTATE: Self = Self(0x0157);
    pub const CB_FINDSTRINGEXACT: Self = Self(0x0158);
    pub const CB_GETTOPINDEX: Self = Self(0x015B);
    pub const CB_SETTOPINDEX: Self = Self(0x015C);
    pub const CB_GETDROPPEDWIDTH: Self = Self(0x015F);
    pub const CB_SETDROPPEDWIDTH: Self = Self(0x0160);
    pub const CB_INITSTORAGE: Self = Self(0x0161);
}

impl From<u32> for WinMsg {
    fn from(value: u32) -> Self {
        Self(value)
    }
}

impl From<WinMsg> for u32 {
    fn from(value: WinMsg) -> Self {
        value.0
    }
}

/// Low 16 bits of a `u64` (a `WORD`), for the `wParam`/`lParam` decoders —
/// also used by the WM_VSCROLL dispatch to decode the SB_* code.
#[must_use]
pub(crate) fn low_word(value: u64) -> u16 {
    u16::try_from(value & 0xFFFF).unwrap_or(0)
}

/// High 16 bits of a `u64` (a `WORD`), for the `wParam`/`lParam` decoders —
/// also used by the WM_VSCROLL dispatch to decode the thumb position.
#[must_use]
pub(crate) fn high_word(value: u64) -> u16 {
    u16::try_from((value >> 16) & 0xFFFF).unwrap_or(0)
}

/// `WM_COMMAND` payload: `wParam = MAKEWPARAM(id, notify)`, `lParam` is the
/// child control's HWND (0 for menus / accelerators).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandPayload {
    /// The command id (low word of `wParam`).
    pub id: u16,
    /// The notification code (high word of `wParam`).
    pub notify: u16,
    /// The control that sent the command (`lParam`; plain `u64` until the
    /// `Hwnd` newtype lane).
    pub control: u64,
}

impl CommandPayload {
    /// Decode a `WM_COMMAND` `wParam`/`lParam` pair.
    #[must_use]
    pub fn decode(wparam: u64, lparam: u64) -> Self {
        Self {
            id: low_word(wparam),
            notify: high_word(wparam),
            control: lparam,
        }
    }
}

/// Pack a `WM_COMMAND` `wParam` (`MAKEWPARAM(id, notify)`).
#[must_use]
pub fn make_command_wparam(id: u64, notify: u64) -> u64 {
    (id & 0xFFFF) | (notify << 16)
}

/// `WM_KEYDOWN` / `WM_KEYUP` payload.
///
/// The virtual-key code is the low word of `wParam`; the repeat count and the
/// extended-key / Alt bits come from `lParam`. All Win32 VK codes fit in a
/// byte, so the low-word extraction matches the low-byte checks the dispatch
/// sites historically used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyDownPayload {
    /// The virtual-key code (low word of `wParam`).
    pub vk: u16,
    /// The repeat count (low word of `lParam`).
    pub repeat: u16,
    /// Whether the extended-key bit (bit 24 of `lParam`) is set.
    pub extended: bool,
    /// Whether the Alt key is down (bit 29 of `lParam`).
    pub alt_down: bool,
}

impl KeyDownPayload {
    /// Decode a `WM_KEYDOWN`/`WM_KEYUP` `wParam`/`lParam` pair.
    #[must_use]
    pub fn decode(wparam: u64, lparam: u64) -> Self {
        Self {
            vk: low_word(wparam),
            repeat: low_word(lparam),
            extended: lparam & (1 << 24) != 0,
            alt_down: lparam & (1 << 29) != 0,
        }
    }
}

/// `WM_SIZE` payload: `lParam = MAKELPARAM(width, height)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SizePayload {
    /// The client width (low word of `lParam`).
    pub width: u16,
    /// The client height (high word of `lParam`).
    pub height: u16,
}

impl SizePayload {
    /// Decode a `WM_SIZE` `lParam`.
    #[must_use]
    pub fn decode(lparam: u64) -> Self {
        Self {
            width: low_word(lparam),
            height: high_word(lparam),
        }
    }
}
