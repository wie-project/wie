//! Winit-to-Win32 input event mapping.
//!
//! Win32 message constants and helpers for posting mouse/keyboard/resize
//! messages via [`GuestHandle::post_message`].

// ---------------------------------------------------------------------------
// Win32 message constants
//
// Single source of truth: the values live in `wie_runtime::host::WinMsg`
// (re-exported from `wie-winapi`'s `user32::wm`); these `pub(crate) const`
// aliases keep the host-side type `u32` (the `post_message` boundary) while
// referencing the same constants the emulator core dispatches on.
// ---------------------------------------------------------------------------

use wie_runtime::host::{Dimension, WinMsg};
use wie_runtime::{Side, scan_code_for_side};

pub(crate) const WM_KEYDOWN: u32 = WinMsg::WM_KEYDOWN.as_u32();
pub(crate) const WM_KEYUP: u32 = WinMsg::WM_KEYUP.as_u32();
pub(crate) const WM_CHAR: u32 = WinMsg::WM_CHAR.as_u32();
pub(crate) const WM_SYSKEYDOWN: u32 = WinMsg::WM_SYSKEYDOWN.as_u32();
pub(crate) const WM_SYSKEYUP: u32 = WinMsg::WM_SYSKEYUP.as_u32();
pub(crate) const WM_SYSCHAR: u32 = WinMsg::WM_SYSCHAR.as_u32();

/// Posted by the host menu bar (and control activation) with
/// `wParam = MAKEWPARAM(item_id, 0)`.
pub(crate) const WM_COMMAND: u32 = WinMsg::WM_COMMAND.as_u32();

pub(crate) const WM_MOUSEMOVE: u32 = WinMsg::WM_MOUSEMOVE.as_u32();
pub(crate) const WM_LBUTTONDOWN: u32 = WinMsg::WM_LBUTTONDOWN.as_u32();
pub(crate) const WM_LBUTTONUP: u32 = WinMsg::WM_LBUTTONUP.as_u32();
pub(crate) const WM_LBUTTONDBLCLK: u32 = WinMsg::WM_LBUTTONDBLCLK.as_u32();
pub(crate) const WM_RBUTTONDOWN: u32 = WinMsg::WM_RBUTTONDOWN.as_u32();
pub(crate) const WM_RBUTTONUP: u32 = WinMsg::WM_RBUTTONUP.as_u32();
pub(crate) const WM_MBUTTONDOWN: u32 = WinMsg::WM_MBUTTONDOWN.as_u32();
pub(crate) const WM_MBUTTONUP: u32 = WinMsg::WM_MBUTTONUP.as_u32();
pub(crate) const WM_MOUSEWHEEL: u32 = WinMsg::WM_MOUSEWHEEL.as_u32();
pub(crate) const WM_MOUSEHWHEEL: u32 = WinMsg::WM_MOUSEHWHEEL.as_u32();

pub(crate) const WM_SIZE: u32 = WinMsg::WM_SIZE.as_u32();
pub(crate) const WM_SYSCOMMAND: u32 = WinMsg::WM_SYSCOMMAND.as_u32();
/// `WM_SYSCOMMAND` wParam: restore a minimized or maximized window.
pub(crate) const SC_RESTORE: u64 = 0xF120;
/// `GWL_STYLE` bit of a minimized window.
pub(crate) const WS_MINIMIZE: u32 = 0x2000_0000;
pub(crate) const WM_MOVE: u32 = WinMsg::WM_MOVE.as_u32();
pub(crate) const WM_PAINT: u32 = WinMsg::WM_PAINT.as_u32();
pub(crate) const WM_NULL: u32 = WinMsg::WM_NULL.as_u32();
pub(crate) const WM_INITMENU: u32 = WinMsg::WM_INITMENU.as_u32();
pub(crate) const WM_INITMENUPOPUP: u32 = WinMsg::WM_INITMENUPOPUP.as_u32();
pub(crate) const WM_CLOSE: u32 = WinMsg::WM_CLOSE.as_u32();
pub(crate) const WM_ACTIVATE: u32 = WinMsg::WM_ACTIVATE.as_u32();
/// `WM_ACTIVATE` wParam: the window lost / gained activation.
pub(crate) const WA_INACTIVE: u64 = 0;
pub(crate) const WA_ACTIVE: u64 = 1;
pub(crate) const WM_SETFOCUS: u32 = WinMsg::WM_SETFOCUS.as_u32();
pub(crate) const WM_KILLFOCUS: u32 = WinMsg::WM_KILLFOCUS.as_u32();
pub(crate) const WM_MOUSEHOVER: u32 = WinMsg::WM_MOUSEHOVER.as_u32();
pub(crate) const WM_MOUSELEAVE: u32 = WinMsg::WM_MOUSELEAVE.as_u32();

/// The input method starts and ends (`WM_IME_COMPOSITION` lies between).
pub(crate) const WM_IME_STARTCOMPOSITION: u32 = WinMsg::WM_IME_STARTCOMPOSITION.as_u32();
pub(crate) const WM_IME_ENDCOMPOSITION: u32 = WinMsg::WM_IME_ENDCOMPOSITION.as_u32();
/// `WM_DROPFILES` — wParam is the fake HDROP; lParam is the drop point.
pub(crate) const WM_DROPFILES: u32 = WinMsg::WM_DROPFILES.as_u32();

/// `WM_SETCURSOR` — the system sends it to the window under the pointer before
/// a client-area mouse message; wParam is that window and lParam packs
/// [`HTCLIENT`] in the low word and the mouse message id in the high word.
///
/// It is the ONLY way a Win32 app selects a cursor (`SetCursor` from the
/// handler), so a guest that is never sent it can never ask for — or hide — the
/// pointer. SDL2 is exactly such a guest: its `SDL_ShowCursor(0)` only clears
/// its saved `HCURSOR`, and the hide lands when its `WM_SETCURSOR` handler
/// calls `SetCursor(NULL)`.
pub(crate) const WM_SETCURSOR: u32 = WinMsg::WM_SETCURSOR.as_u32();

/// The `HTCLIENT` hit-test code `WM_SETCURSOR`'s lParam carries — the pointer is
/// over the client area, not a border or scroll bar.
pub(crate) const HTCLIENT: u16 = 1;

/// Mouse-key state flags (wParam of mouse messages).
pub(crate) const MK_LBUTTON: u16 = 0x0001;
pub(crate) const MK_RBUTTON: u16 = 0x0002;
pub(crate) const MK_SHIFT: u16 = 0x0004;
pub(crate) const MK_CONTROL: u16 = 0x0008;
pub(crate) const MK_MBUTTON: u16 = 0x0010;

/// The double-click time window (ms) the host uses to synthesize
/// `WM_LBUTTONDBLCLK` from two rapid presses — the Windows
/// `GetDoubleClickTime` default.
pub(crate) const DOUBLE_CLICK_TIME_MS: u64 = 500;

/// The double-click slop: the second press must land within this many LOGICAL
/// 96-DPI pixels of the first press (the Windows `SM_CXDOUBLECLK` /
/// `SM_CYDOUBLECLK` default is 4 px). Winit reports cursor positions in
/// PHYSICAL pixels, so the comparison scales this by the window's device
/// scale factor via [`double_click_slop`].
pub(crate) const DOUBLE_CLICK_SLOP_PX: f64 = 4.0;

// ---------------------------------------------------------------------------
// Helper functions
// ---------------------------------------------------------------------------

/// Pack low-word x, high-word y into a single LPARAM.
/// Equivalent to Win32 `MAKELPARAM(x, y)`.
#[must_use]
pub(crate) fn make_lparam(x: u16, y: u16) -> u64 {
    u64::from(x) | (u64::from(y) << 16)
}

/// Pack two WORDs into a WPARAM (same bit layout as MAKELPARAM).
#[must_use]
pub(crate) fn make_wparam(lo: u16, hi: u16) -> u64 {
    u64::from(lo) | (u64::from(hi) << 16)
}

// ---------------------------------------------------------------------------
// Device-scale-factor conversion
//
// The guest window is a LOGICAL 96-DPI surface (the DIB the guest paints);
// winit reports PHYSICAL pixels. One rounding rule — round half away from
// zero, `f64::round` — is applied at every physical↔logical boundary so a
// round-trip never drifts between call sites. At scale factor 1.0 every
// conversion is the identity for integer input, i.e. byte-identical to the
// pre-scale-factor behavior.
// ---------------------------------------------------------------------------

/// Convert a winit PHYSICAL pixel value to a guest LOGICAL (96-DPI) pixel
/// value: `physical ÷ scale_factor`, rounded half away from zero.
#[must_use]
pub(crate) fn physical_to_logical(physical: f64, scale_factor: f64) -> f64 {
    (physical / scale_factor).round()
}

/// Convert a winit PHYSICAL window extent to the guest LOGICAL (96-DPI)
/// [`Dimension`] — the size the window record and WM_SIZE carry. One
/// conversion point for the resize path; callers never re-derive the pair.
#[must_use]
pub(crate) fn physical_size_to_dimension(width: u32, height: u32, scale_factor: f64) -> Dimension {
    Dimension::new(
        logical_pixel(width, scale_factor),
        logical_pixel(height, scale_factor),
    )
}

/// One logical pixel: `physical ÷ scale_factor`, rounded, in the i32 domain
/// the window record stores (`physical_to_logical` is already integral after
/// `.round()`, so the `as u32` cast is exact — the same style the rest of
/// this module's scale conversions use).
#[must_use]
fn logical_pixel(physical: u32, scale_factor: f64) -> i32 {
    i32::try_from(physical_to_logical(f64::from(physical), scale_factor) as u32).unwrap_or(0)
}

/// Pack a guest [`Dimension`] into a `WM_SIZE` LPARAM (`MAKELPARAM(w, h)`).
#[must_use]
pub(crate) fn size_to_wm_size_lparam(size: Dimension) -> u64 {
    make_lparam(
        u16::try_from(size.width.max(0)).unwrap_or(0),
        u16::try_from(size.height.max(0)).unwrap_or(0),
    )
}

/// Convert a PHYSICAL pixel DELTA (a scroll delta, a drag distance) to
/// LOGICAL 96-DPI units: `delta ÷ scale_factor`, WITHOUT rounding.
///
/// Deltas accumulate across events (the wheel-notch accumulator, drag
/// distance), so rounding each event would alias away sub-pixel motion —
/// a 1.5 px event must stay 1.5, not bounce between 1 and 2. The rounded
/// [`physical_to_logical`] is for discrete coordinates, which land on
/// integer guest pixels.
#[must_use]
pub(crate) fn physical_delta_to_logical(delta: f64, scale_factor: f64) -> f64 {
    delta / scale_factor
}

/// Convert a LOGICAL pixel DELTA to PHYSICAL units, WITHOUT rounding (the
/// counterpart of [`physical_delta_to_logical`]).
#[must_use]
pub(crate) fn logical_delta_to_physical(delta: f64, scale_factor: f64) -> f64 {
    delta * scale_factor
}

/// The double-click slop in PHYSICAL pixels at `scale_factor`: winit cursor
/// positions are physical, while [`DOUBLE_CLICK_SLOP_PX`] is a logical
/// 96-DPI distance.
#[must_use]
pub(crate) fn double_click_slop(scale_factor: f64) -> f64 {
    logical_delta_to_physical(DOUBLE_CLICK_SLOP_PX, scale_factor)
}

// ---------------------------------------------------------------------------
// Virtual-key code mapping (winit PhysicalKey → Win32 VK_*)
// ---------------------------------------------------------------------------

/// Map a winit `PhysicalKey` to its Win32 virtual-key code AND the hardware
/// side the host pressed — the pair [`key_lparam`] needs.
///
/// Windows has one virtual key per Shift/Control/Alt *pair* but two scan codes,
/// so the VK alone cannot say which key went down; winit is the only layer that
/// knows. Everything else is [`Side::Left`], which is what the plain
/// (non-`E0`) scan code means. Unrecognised keys are `(0, Side::Left)`.
#[must_use]
pub(crate) fn virt_key_and_side_from_physical(key: winit::keyboard::PhysicalKey) -> (u16, Side) {
    use winit::keyboard::KeyCode;
    let winit::keyboard::PhysicalKey::Code(code) = key else {
        return (0, Side::Left);
    };
    let side = match code {
        KeyCode::ShiftRight | KeyCode::ControlRight | KeyCode::AltRight => Side::Right,
        _ => Side::Left,
    };
    (virtual_key_of(code), side)
}

/// The virtual-key code of a resolved winit `KeyCode`; 0 when unmapped.
fn virtual_key_of(code: winit::keyboard::KeyCode) -> u16 {
    use winit::keyboard::KeyCode::*;
    match code {
        Backspace => 0x08,
        Tab => 0x09,
        Enter => 0x0D,
        ShiftLeft | ShiftRight => 0x10,
        // Cmd is what a Mac user presses for the shortcuts Windows puts on Ctrl.
        ControlLeft | ControlRight | SuperLeft | SuperRight => 0x11,
        AltLeft | AltRight => 0x12,
        Pause => 0x13,
        CapsLock => 0x14,
        Escape => 0x1B,
        Space => 0x20,
        PageUp => 0x21,
        PageDown => 0x22,
        End => 0x23,
        Home => 0x24,
        ArrowLeft => 0x25,
        ArrowUp => 0x26,
        ArrowRight => 0x27,
        ArrowDown => 0x28,
        Insert => 0x2D,
        Delete => 0x2E,
        Digit0 => 0x30,
        Digit1 => 0x31,
        Digit2 => 0x32,
        Digit3 => 0x33,
        Digit4 => 0x34,
        Digit5 => 0x35,
        Digit6 => 0x36,
        Digit7 => 0x37,
        Digit8 => 0x38,
        Digit9 => 0x39,
        KeyA => 0x41,
        KeyB => 0x42,
        KeyC => 0x43,
        KeyD => 0x44,
        KeyE => 0x45,
        KeyF => 0x46,
        KeyG => 0x47,
        KeyH => 0x48,
        KeyI => 0x49,
        KeyJ => 0x4A,
        KeyK => 0x4B,
        KeyL => 0x4C,
        KeyM => 0x4D,
        KeyN => 0x4E,
        KeyO => 0x4F,
        KeyP => 0x50,
        KeyQ => 0x51,
        KeyR => 0x52,
        KeyS => 0x53,
        KeyT => 0x54,
        KeyU => 0x55,
        KeyV => 0x56,
        KeyW => 0x57,
        KeyX => 0x58,
        KeyY => 0x59,
        KeyZ => 0x5A,
        Numpad0 => 0x60,
        Numpad1 => 0x61,
        Numpad2 => 0x62,
        Numpad3 => 0x63,
        Numpad4 => 0x64,
        Numpad5 => 0x65,
        Numpad6 => 0x66,
        Numpad7 => 0x67,
        Numpad8 => 0x68,
        Numpad9 => 0x69,
        NumpadMultiply => 0x6A,
        NumpadAdd => 0x6B,
        NumpadSubtract => 0x6D,
        NumpadDecimal => 0x6E,
        NumpadDivide => 0x6F,
        F1 => 0x70,
        F2 => 0x71,
        F3 => 0x72,
        F4 => 0x73,
        F5 => 0x74,
        F6 => 0x75,
        F7 => 0x76,
        F8 => 0x77,
        F9 => 0x78,
        F10 => 0x79,
        F11 => 0x7A,
        F12 => 0x7B,
        Semicolon => 0xBA,
        Equal => 0xBB,
        Comma => 0xBC,
        Minus => 0xBD,
        Period => 0xBE,
        Slash => 0xBF,
        Backquote => 0xC0,
        BracketLeft => 0xDB,
        Backslash => 0xDC,
        BracketRight => 0xDD,
        Quote => 0xDE,
        _ => 0,
    }
}

// ---------------------------------------------------------------------------
// Key-message LPARAM (the USER32 bit packing)
// ---------------------------------------------------------------------------

/// The `lParam` of a `WM_KEYDOWN` / `WM_KEYUP` (and their `WM_SYSKEY*` twins):
/// repeat count in bits 0-15, the set-1 scan code in bits 16-23, the `E0`
/// prefix in bit 24, context in bit 29 (always 0 — no `Alt` context is
/// recorded), previous key state in bit 30 and the transition in bit 31
/// (1 = release).
///
/// The scan code is not decoration: SDL2's Windows backend derives
/// `keysym.scancode` from bits 16-24 alone, so an `lParam` of 0 is a key event
/// with `SDL_SCANCODE_UNKNOWN`, which SDL drops before the guest sees it.
/// [`scan_code_for_side`] is the same table `MapVirtualKey` answers from, so a
/// guest comparing the two cannot see a disagreement.
///
/// The repeat count stays 1 and bit 30 stays clear on a press; the caller adds
/// [`PREVIOUS_DOWN`] to an auto-repeat. A release always carries bit 30, because
/// a release always follows a key that was down.
#[must_use]
pub(crate) fn key_lparam(vk: u16, side: Side, pressed: bool) -> u64 {
    /// 1 = key release, 0 = key press.
    const TRANSITION: u64 = 1 << 31;
    let (make, extended) = match scan_code_for_side(vk, side) {
        Some(code) => (u64::from(code.make), u64::from(code.extended)),
        // A key the table does not know: the repeat count is still a valid
        // message, and a zero scan code is the one thing a guest can read as
        // "this key has no hardware code".
        None => (0, 0),
    };
    let mut lparam = 1 | (make << 16) | (extended << 24);
    if !pressed {
        lparam |= PREVIOUS_DOWN | TRANSITION;
    }
    lparam
}

/// Key message `lParam` bit: the key was already down (auto-repeat, release).
pub(crate) const PREVIOUS_DOWN: u64 = 1 << 30;
/// Key message `lParam` bit: Alt was held.
pub(crate) const ALT_HELD: u64 = 1 << 29;

/// The character Windows makes of `typed` while Ctrl is held: a control code
/// for the letters and a few others, nothing for the rest.
pub(crate) fn control_char(typed: char) -> Option<char> {
    match typed {
        'a'..='z' | 'A'..='Z' | '[' | '\\' | ']' => char::from_u32(u32::from(typed) & 0x1F),
        '\r' => Some('\n'),
        '\x08' => Some('\x7F'),
        ' ' | '\t' | '\x1B' => Some(typed),
        _ => None,
    }
}

/// Whether Option + key typed a symbol the layout has nowhere else, as AltGr
/// does on Windows (`{` or `@` on a French or German keyboard). Any other
/// character means Option was Alt: `ƒ` is Alt+F.
pub(crate) fn option_is_altgr(typed: &str, without_modifiers: Option<&str>) -> bool {
    let mut chars = typed.chars();
    matches!((chars.next(), chars.next()), (Some(c), None) if c.is_ascii_graphic() || c == '€')
        && without_modifiers.is_none_or(|plain| !plain.eq_ignore_ascii_case(typed))
}

#[cfg(test)]
mod tests {
    use super::{
        DOUBLE_CLICK_SLOP_PX, control_char, double_click_slop, key_lparam,
        logical_delta_to_physical, option_is_altgr, physical_delta_to_logical, physical_to_logical,
        virt_key_and_side_from_physical,
    };
    use wie_runtime::Side;
    use winit::keyboard::{KeyCode, PhysicalKey};

    /// Ctrl+C is 0x03, not the letter: an edit field would type a `c`.
    #[test]
    fn ctrl_turns_letters_into_control_codes() {
        assert_eq!(control_char('c'), Some('\x03'));
        assert_eq!(control_char('S'), Some('\x13'));
        assert_eq!(control_char('\r'), Some('\n'));
        assert_eq!(control_char('1'), None);
    }

    #[test]
    fn option_is_alt_unless_it_types_a_symbol() {
        assert!(!option_is_altgr("ƒ", Some("f")));
        assert!(!option_is_altgr("\r", None));
        assert!(!option_is_altgr("f", Some("F")));
        assert!(option_is_altgr("{", Some("8")));
        assert!(option_is_altgr("@", Some("l")));
    }

    /// A press carries the scan code in bits 16-23 and nothing in bits 24-31
    /// for a plain key: `Y` is set-1 code 0x15.
    #[test]
    fn plain_key_press_lparam_is_repeat_plus_scan_code() {
        assert_eq!(key_lparam(0x59, Side::Left, true), 0x0015_0001); // VK_Y
        assert_eq!(key_lparam(0x41, Side::Left, true), 0x001E_0001); // VK_A
    }

    /// An extended key sets bit 24 (the `E0` prefix) — left arrow is `E0 4B`.
    #[test]
    fn extended_key_press_sets_bit_24() {
        let lparam = key_lparam(0x25, Side::Left, true); // VK_LEFT
        assert_eq!(lparam, 0x014B_0001);
        assert_eq!((lparam >> 16) & 0xFF, 0x4B, "scan code");
        assert_eq!(lparam & (1 << 24), 1 << 24, "extended flag");
        assert_eq!(lparam & (1 << 31), 0, "still a press");
    }

    /// A release is the same message plus bit 30 (previous state) and bit 31
    /// (transition), and it is the only place bit 30 is set.
    #[test]
    fn release_sets_previous_state_and_transition() {
        assert_eq!(key_lparam(0x59, Side::Left, false), 0xC015_0001);
        assert_eq!(key_lparam(0x25, Side::Left, false), 0xC14B_0001);
        assert_eq!(key_lparam(0x59, Side::Left, true) & (1 << 30), 0);
    }

    /// The VK alone cannot name the key: right Control is `E0 1D`, left is
    /// `1D`, and both report the same VK.
    #[test]
    fn side_selects_the_scan_code_of_a_modifier_pair() {
        assert_eq!(key_lparam(0x11, Side::Left, true), 0x001D_0001);
        assert_eq!(key_lparam(0x11, Side::Right, true), 0x011D_0001);
        assert_eq!(key_lparam(0x10, Side::Right, true), 0x0036_0001);
    }

    /// The winit side comes from the same match that produces the VK, so the
    /// right-hand modifiers are the only ones that answer `Side::Right`.
    #[test]
    fn physical_right_hand_modifiers_map_to_the_right_side() {
        for (code, vk) in [
            (KeyCode::ShiftLeft, 0x10),
            (KeyCode::ControlLeft, 0x11),
            (KeyCode::AltLeft, 0x12),
        ] {
            assert_eq!(
                virt_key_and_side_from_physical(PhysicalKey::Code(code)),
                (vk, Side::Left),
                "{code:?}"
            );
        }
        for (code, vk) in [
            (KeyCode::ShiftRight, 0x10),
            (KeyCode::ControlRight, 0x11),
            (KeyCode::AltRight, 0x12),
        ] {
            assert_eq!(
                virt_key_and_side_from_physical(PhysicalKey::Code(code)),
                (vk, Side::Right),
                "{code:?}"
            );
        }
        assert_eq!(
            virt_key_and_side_from_physical(PhysicalKey::Code(KeyCode::KeyY)),
            (0x59, Side::Left)
        );
    }

    /// At scale factor 1.0 the conversions are the identity — the
    /// pre-scale-factor behavior — for the integer values real input
    /// produces.
    #[test]
    fn unit_scale_factor_is_identity() {
        for p in [0.0, 1.0, 4.0, 100.0, 480.0, 640.0, 1280.0] {
            assert_eq!(physical_to_logical(p, 1.0), p);
        }
        assert_eq!(double_click_slop(1.0), DOUBLE_CLICK_SLOP_PX);
    }

    /// logical == physical ÷ sf for exact divisions.
    #[test]
    fn logical_is_physical_divided_by_scale() {
        assert_eq!(physical_to_logical(1280.0, 2.0), 640.0);
        assert_eq!(physical_to_logical(960.0, 2.0), 480.0);
        assert_eq!(physical_to_logical(300.0, 1.5), 200.0);
    }

    /// Ties round half away from zero (320.5 → 321, not 320).
    #[test]
    fn rounding_is_half_away_from_zero() {
        assert_eq!(physical_to_logical(641.0, 2.0), 321.0);
        assert_eq!(physical_to_logical(643.0, 2.0), 322.0);
        assert_eq!(physical_to_logical(5.0, 2.0), 3.0);
    }

    /// The slop scales linearly with the device scale factor.
    #[test]
    fn double_click_slop_scales_with_factor() {
        assert_eq!(double_click_slop(2.0), 8.0);
        assert_eq!(double_click_slop(1.5), 6.0);
    }

    /// Deltas convert WITHOUT rounding — a 3-px physical delta at 2× is
    /// 1.5 logical, not 2 (the wheel accumulator depends on the fraction
    /// surviving).
    #[test]
    fn delta_conversions_preserve_fractions() {
        assert_eq!(physical_delta_to_logical(3.0, 2.0), 1.5);
        assert_eq!(physical_delta_to_logical(1.0, 1.5), 1.0 / 1.5);
        assert_eq!(logical_delta_to_physical(1.5, 2.0), 3.0);
        assert_eq!(logical_delta_to_physical(1.0, 1.5), 1.5);
    }

    /// Delta conversions round-trip exactly at any factor.
    #[test]
    fn delta_conversions_round_trip() {
        for sf in [1.0, 1.5, 2.0, 3.0] {
            for d in [0.5, 1.0, 40.0, 120.0, 250.0] {
                assert_eq!(
                    logical_delta_to_physical(physical_delta_to_logical(d, sf), sf),
                    d
                );
            }
        }
    }
}
