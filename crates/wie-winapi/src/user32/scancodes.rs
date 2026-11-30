//! Set-1 (PC/XT) scan codes: the one place a virtual-key code becomes a
//! hardware scan code.
//!
//! Three guest-visible surfaces need this mapping and they must agree, or a
//! guest sees a key on one and not the other:
//!
//! - `WM_KEYDOWN` / `WM_KEYUP` `lParam` bits 16-23 (the scan code) and bit 24
//!   (the `E0` prefix). SDL2's Windows backend derives `keysym.scancode` from
//!   exactly those bits, so a message with `lParam == 0` is a key event with
//!   `SDL_SCANCODE_UNKNOWN` — which SDL drops, and which is why a guest that
//!   reads key codes (rather than `WM_CHAR` text) never saw a key press.
//! - `MapVirtualKey*`: `MAPVK_VK_TO_VSC` is this table, `MAPVK_VK_TO_VSC_EX`
//!   returns the same code with `0xE0` in the high byte for an extended key.
//! - `RAWKEYBOARD.MakeCode` / `.Flags` in a synthesized `WM_INPUT`.
//!
//! # Where the mapping is not injective
//!
//! Windows has one virtual key for each *pair* of `Shift`/`Control`/`Alt`
//! keys, but two scan codes. `scan_code` answers with the left-hand key, and
//! [`scan_code_for_side`] answers with the one the host actually pressed — the
//! host is the only caller that knows, because winit reports `ShiftLeft` and
//! `ShiftRight` separately while a guest only ever sees `VK_SHIFT`.
//!
//! `VK_PAUSE` is the one entry that cannot be expressed: its real sequence is
//! `E1 1D 45` (three bytes, and the only `E1` key). SDL and every guest that
//! asks only ever compare the trailing make code, so that is what we report.

/// A hardware scan code plus the `E0` prefix that distinguishes the extended
/// keys sharing a code with a non-extended one (`E0 1D` is right `Control`,
/// `1D` is left).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScanCode {
    /// The set-1 make code (`lParam >> 16 & 0xFF`).
    pub make: u8,
    /// Whether the key is sent with the `E0` prefix (`lParam` bit 24).
    pub extended: bool,
}

impl ScanCode {
    const fn plain(make: u8) -> Self {
        Self {
            make,
            extended: false,
        }
    }

    const fn extended(make: u8) -> Self {
        Self {
            make,
            extended: true,
        }
    }

    /// `MAPVK_VK_TO_VSC_EX`'s result: the make code, with `0xE0` above it for
    /// an extended key.
    #[must_use]
    pub const fn to_vsc_ex(self) -> u16 {
        if self.extended {
            u16::from_be_bytes([0xE0, self.make])
        } else {
            self.make as u16
        }
    }
}

/// The left/right distinction a guest cannot make for the three modifier
/// pairs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    /// Left-hand key (no `E0` prefix).
    Left,
    /// Right-hand key (`E0` prefix).
    Right,
}

/// The scan code of a virtual key, answering the left-hand key for
/// `VK_SHIFT` / `VK_CONTROL` / `VK_MENU`.
#[must_use]
pub const fn scan_code(vk: u16) -> Option<ScanCode> {
    scan_code_for_side(vk, Side::Left)
}

/// The scan code of a virtual key on a named side. Only `VK_SHIFT`,
/// `VK_CONTROL` and `VK_MENU` differ; every other key ignores `side`.
#[must_use]
pub const fn scan_code_for_side(vk: u16, side: Side) -> Option<ScanCode> {
    let code = match vk {
        // ── Controls and whitespace ────────────────────────────────────
        0x08 => ScanCode::plain(0x0E), // VK_BACK
        0x09 => ScanCode::plain(0x0F), // VK_TAB
        0x0D => ScanCode::plain(0x1C), // VK_RETURN
        0x1B => ScanCode::plain(0x01), // VK_ESCAPE
        0x20 => ScanCode::plain(0x39), // VK_SPACE
        0x14 => ScanCode::plain(0x3A), // VK_CAPITAL

        // ── Modifiers ─────────────────────────────────────────────────
        0x10 => match side {
            // VK_SHIFT
            Side::Left => ScanCode::plain(0x2A),
            Side::Right => ScanCode::plain(0x36),
        },
        0x11 => match side {
            // VK_CONTROL
            Side::Left => ScanCode::plain(0x1D),
            Side::Right => ScanCode::extended(0x1D),
        },
        0x12 => match side {
            // VK_MENU
            Side::Left => ScanCode::plain(0x38),
            Side::Right => ScanCode::extended(0x38),
        },

        // ── Letters (`QWERTYUIOP`, `ASDFGHJKL`, `ZXCVBNM`) ────────────
        0x41 => ScanCode::plain(0x1E), // VK_A .. VK_M (contiguous VKs)
        0x42 => ScanCode::plain(0x30),
        0x43 => ScanCode::plain(0x2E),
        0x44 => ScanCode::plain(0x20),
        0x45 => ScanCode::plain(0x12),
        0x46 => ScanCode::plain(0x21),
        0x47 => ScanCode::plain(0x22),
        0x48 => ScanCode::plain(0x23),
        0x49 => ScanCode::plain(0x17),
        0x4A => ScanCode::plain(0x24),
        0x4B => ScanCode::plain(0x25),
        0x4C => ScanCode::plain(0x26),
        0x4D => ScanCode::plain(0x32),
        0x4E => ScanCode::plain(0x31),
        0x4F => ScanCode::plain(0x18),
        0x50 => ScanCode::plain(0x19),
        0x51 => ScanCode::plain(0x10),
        0x52 => ScanCode::plain(0x13),
        0x53 => ScanCode::plain(0x1F),
        0x54 => ScanCode::plain(0x14),
        0x55 => ScanCode::plain(0x16),
        0x56 => ScanCode::plain(0x2F),
        0x57 => ScanCode::plain(0x11),
        0x58 => ScanCode::plain(0x2D),
        0x59 => ScanCode::plain(0x15),
        0x5A => ScanCode::plain(0x2C),

        // ── Digit row (`1234567890`) ──────────────────────────────────
        0x31 => ScanCode::plain(0x02),
        0x32 => ScanCode::plain(0x03),
        0x33 => ScanCode::plain(0x04),
        0x34 => ScanCode::plain(0x05),
        0x35 => ScanCode::plain(0x06),
        0x36 => ScanCode::plain(0x07),
        0x37 => ScanCode::plain(0x08),
        0x38 => ScanCode::plain(0x09),
        0x39 => ScanCode::plain(0x0A),
        0x30 => ScanCode::plain(0x0B),

        // ── Function row ──────────────────────────────────────────────
        0x70..=0x79 => ScanCode::plain(0x3B + (vk as u8 - 0x70)), // VK_F1..F10
        0x7A => ScanCode::plain(0x57),                            // VK_F11
        0x7B => ScanCode::plain(0x58),                            // VK_F12

        // ── Navigation (extended) ─────────────────────────────────────
        0x2D => ScanCode::extended(0x52), // VK_INSERT
        0x2E => ScanCode::extended(0x53), // VK_DELETE
        0x24 => ScanCode::extended(0x47), // VK_HOME
        0x23 => ScanCode::extended(0x4F), // VK_END
        0x21 => ScanCode::extended(0x49), // VK_PRIOR
        0x22 => ScanCode::extended(0x51), // VK_NEXT
        0x25 => ScanCode::extended(0x4B), // VK_LEFT
        0x27 => ScanCode::extended(0x4D), // VK_RIGHT
        0x26 => ScanCode::extended(0x48), // VK_UP
        0x28 => ScanCode::extended(0x50), // VK_DOWN

        // ── System keys ───────────────────────────────────────────────
        0x2C => ScanCode::extended(0x37), // VK_SNAPSHOT
        0x13 => ScanCode::plain(0x45),    // VK_PAUSE (real sequence E1 1D 45)
        0x91 => ScanCode::plain(0x46),    // VK_SCROLL
        0x5B => ScanCode::extended(0x5B), // VK_LWIN
        0x5C => ScanCode::extended(0x5C), // VK_RWIN
        0x5D => ScanCode::extended(0x5D), // VK_APPS

        // ── Numpad ───────────────────────────────────────────────────
        0x90 => ScanCode::plain(0x45),    // VK_NUMLOCK
        0x6A => ScanCode::plain(0x37),    // VK_MULTIPLY
        0x6B => ScanCode::plain(0x4E),    // VK_ADD
        0x6D => ScanCode::plain(0x4A),    // VK_SUBTRACT
        0x6E => ScanCode::plain(0x53),    // VK_DECIMAL
        0x6F => ScanCode::extended(0x35), // VK_DIVIDE
        // VK_NUMPAD0..9 — the digit keys, not a stride: the numpad orders its
        // codes by position (7 is above 4, 4 above 1), not by value.
        0x60 => ScanCode::plain(0x52), // VK_NUMPAD0
        0x61 => ScanCode::plain(0x4F), // VK_NUMPAD1
        0x62 => ScanCode::plain(0x50), // VK_NUMPAD2
        0x63 => ScanCode::plain(0x51), // VK_NUMPAD3
        0x64 => ScanCode::plain(0x4B), // VK_NUMPAD4
        0x65 => ScanCode::plain(0x4C), // VK_NUMPAD5
        0x66 => ScanCode::plain(0x4D), // VK_NUMPAD6
        0x67 => ScanCode::plain(0x47), // VK_NUMPAD7
        0x68 => ScanCode::plain(0x48), // VK_NUMPAD8
        0x69 => ScanCode::plain(0x49), // VK_NUMPAD9

        // ── OEM punctuation, US layout ────────────────────────────────
        0xBA => ScanCode::plain(0x27), // VK_OEM_1      `;:`
        0xBB => ScanCode::plain(0x0D), // VK_OEM_PLUS   `=+`
        0xBC => ScanCode::plain(0x33), // VK_OEM_COMMA  `,<`
        0xBD => ScanCode::plain(0x0C), // VK_OEM_MINUS  `-_`
        0xBE => ScanCode::plain(0x34), // VK_OEM_PERIOD `.>`
        0xBF => ScanCode::plain(0x35), // VK_OEM_2      `/?`
        0xC0 => ScanCode::plain(0x29), // VK_OEM_3      `` `~ ``
        0xDB => ScanCode::plain(0x1A), // VK_OEM_4      `[{`
        0xDC => ScanCode::plain(0x2B), // VK_OEM_5      `\|`
        0xDD => ScanCode::plain(0x1B), // VK_OEM_6      `]}`
        0xDE => ScanCode::plain(0x28), // VK_OEM_7      `'"`
        0xE2 => ScanCode::plain(0x56), // VK_OEM_102    `<>` (ISO)

        _ => return None,
    };
    Some(code)
}

/// The virtual key a scan code names — `MAPVK_VSC_TO_VK`. `side` selects
/// between the left and right candidates of the modifier pairs.
#[must_use]
pub fn virtual_key(make: u8, extended: bool, side: Side) -> Option<u16> {
    // The table is small and this is only reached from `MapVirtualKey`, so a
    // linear probe over the VK space beats a second hand-maintained table that
    // could disagree with the one above.
    (0u16..=0xFF).find(|&vk| {
        let wanted = scan_code_for_side(vk, side);
        match wanted {
            Some(code) => code.make == make && code.extended == extended,
            None => false,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::{ScanCode, Side, scan_code, scan_code_for_side, virtual_key};

    #[test]
    fn letters_are_the_set_one_codes() {
        // The `Y` the DOOM Retro prompt waits for, and its neighbours.
        assert_eq!(scan_code(0x59), Some(ScanCode::plain(0x15))); // VK_Y
        assert_eq!(scan_code(0x51), Some(ScanCode::plain(0x10))); // VK_Q
        assert_eq!(scan_code(0x5A), Some(ScanCode::plain(0x2C))); // VK_Z
        assert_eq!(scan_code(0x41), Some(ScanCode::plain(0x1E))); // VK_A
        assert_eq!(scan_code(0x0D), Some(ScanCode::plain(0x1C))); // VK_RETURN
        assert_eq!(scan_code(0x20), Some(ScanCode::plain(0x39))); // VK_SPACE
    }

    #[test]
    fn extended_keys_carry_the_prefix() {
        assert_eq!(scan_code(0x25), Some(ScanCode::extended(0x4B))); // VK_LEFT
        assert_eq!(scan_code(0x11), Some(ScanCode::plain(0x1D))); // left Control
        assert_eq!(
            scan_code_for_side(0x11, Side::Right),
            Some(ScanCode::extended(0x1D))
        );
        assert_eq!(
            scan_code_for_side(0x10, Side::Right),
            Some(ScanCode::plain(0x36))
        );
        assert_eq!(ScanCode::extended(0x1D).to_vsc_ex(), 0xE01D);
        assert_eq!(ScanCode::plain(0x1D).to_vsc_ex(), 0x001D);
    }

    #[test]
    fn the_reverse_mapping_agrees_with_the_forward_one() {
        for vk in 0x08_u16..=0xFE {
            let Some(code) = scan_code(vk) else {
                continue;
            };
            // `VK_SHIFT`/`VK_CONTROL`/`VK_MENU` answer their left key, and
            // left Control/Alt share a make code with the non-extended ones.
            let want_side = Side::Left;
            let back = virtual_key(code.make, code.extended, want_side);
            assert_eq!(
                back.map(|found| scan_code(found).map(|c| c.make)),
                Some(Some(code.make)),
                "vk {vk:#04x} -> {code:?}"
            );
        }
    }

    #[test]
    fn unknown_keys_have_no_scan_code() {
        assert_eq!(scan_code(0x00), None);
        assert_eq!(scan_code(0xFF), None);
        assert_eq!(virtual_key(0x00, false, Side::Left), None);
    }
}
