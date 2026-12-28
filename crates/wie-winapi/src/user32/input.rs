use super::scancodes::{ScanCode, Side, scan_code, virtual_key};
use super::wm::WinMsg;
use super::{
    Context, HandlerContext, Result, TME_CANCEL, TME_HOVER, TME_LEAVE, WinApiHandlerResult,
    read_guest_bytes, with_typed_read, with_typed_write, write_guest_bytes,
};
use crate::guest_layout::{TrackMouseEvent, WinPoint, WinRect};
use crate::state::{MOUSE_BUTTON_SLOTS, WinApiState, mouse_button_bit};
use crate::win64_args::{ArgReg, read_arg};
use std::ops::Deref;

/// Handles `USER32.dll!GetAsyncKeyState`.
pub fn handle_get_async_key_state(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let virtual_key_raw = read_arg(engine, ArgReg::Rcx, "GetAsyncKeyState")?;

    let virtual_key = usize::try_from(virtual_key_raw & 0xff).unwrap_or(0);

    // Bit 15: key is currently down.  Bit 0: key was pressed since last call.
    let key_state = key_state_byte(state, virtual_key);
    let result = if key_state & 0x80 != 0 { 0x8001 } else { 0 };

    ctx.finish(result)
}
/// Handles dynamic `USER32.dll!TrackMouseEvent`.
///
/// Records the tracking request on the target window; the host forwards
/// `WM_MOUSEHOVER` / `WM_MOUSELEAVE` only for tracked windows (Windows sends
/// neither without a `TrackMouseEvent` request).
pub fn handle_track_mouse_event(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let track_mouse_event_va = read_arg(engine, ArgReg::Rcx, "TrackMouseEvent")?;

    let mut tracking = false;
    if track_mouse_event_va != 0 {
        // One shared-lock borrow instead of two per-field reads; the layout
        // + pinned offsets live in `crate::guest_layout::TrackMouseEvent`. A
        // read failure keeps the old tolerant semantics (treated as all-zero).
        let (flags, hwnd_track) =
            with_typed_read::<TrackMouseEvent, _, _>(engine, track_mouse_event_va, |tme| {
                Ok((tme.flags, tme.track_window_handle))
            })
            .unwrap_or((0, 0));

        if hwnd_track != 0 && super::is_known_window(state, hwnd_track) {
            if flags & TME_CANCEL != 0 {
                // Cancel tracking (TME_CANCEL with no TME_* arm is a release).
                if let Some(window) = super::find_window_mut(state, hwnd_track) {
                    window.mouse_tracking = false;
                }
            } else if flags & (TME_HOVER | TME_LEAVE) != 0
                && let Some(window) = super::find_window_mut(state, hwnd_track)
            {
                window.mouse_tracking = true;
            }
            tracking = true;
        }
    }

    let return_value = u64::from(tracking);

    ctx.finish(return_value)
}
/// Handles `USER32.dll!GetCursorPos`.
///
/// Reports the latest host-pushed cursor position in guest-logical screen
/// pixels (see `WinApiState::cursor_pos`); `None` before the first host
/// push keeps the legacy `(0, 0)`. Level-triggered: the mirror read is a
/// copy, so repeated calls report the same position.
pub fn handle_get_cursor_pos(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let point_va = read_arg(engine, ArgReg::Rcx, "GetCursorPos")?;

    if point_va != 0 {
        let (x, y) = state.cursor_pos().unwrap_or((0, 0));
        // One shared-lock borrow instead of two per-field writes; the POINT
        // layout lives in `crate::guest_layout::WinPoint`.
        with_typed_write::<WinPoint, _, _>(engine, point_va, |point| {
            point.x = x;
            point.y = y;
            Ok(())
        })
        .context("failed to write POINT for GetCursorPos")?;
    }

    ctx.finish(1)
}
/// Handles `USER32.dll!ClipCursor` (record the clip rect, release when NULL).
///
/// Recorded, not applied: the host presents a guest window rather than a
/// desktop, so there is no host pointer to confine. Storing the rect is still
/// worth it — `GetClipCursor` can then answer what the guest asked for instead
/// of always claiming the full screen, which is what a guest that re-clips
/// after a drag reads back.
pub fn handle_clip_cursor(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let rect_va = read_arg(engine, ArgReg::Rcx, "ClipCursor")?;

    // NULL is the documented release (`ClipCursor(NULL)`).
    let rect = if rect_va == 0 {
        None
    } else {
        Some(
            with_typed_read::<WinRect, _, _>(engine, rect_va, |rect| {
                Ok((rect.left, rect.top, rect.right, rect.bottom))
            })
            .context("failed to read RECT for ClipCursor")?,
        )
    };
    state.window_state().clip_cursor_rect = rect;
    tracing::debug!(rect_va, clip = ?rect, "ClipCursor");

    ctx.finish(1)
}
/// Handles `USER32.dll!GetClipCursor`.
///
/// Answers the rect the guest last clipped to, or the full display rect when it
/// never clipped (Windows reports the whole screen for an unclipped cursor).
pub fn handle_get_clip_cursor(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let rect_va = read_arg(engine, ArgReg::Rcx, "GetClipCursor")?;

    let display = state.display;
    let clip = state.window_state().clip_cursor_rect;
    let success = rect_va != 0;
    if success {
        let (left, top, right, bottom) = clip.unwrap_or_else(|| display.virtual_screen());
        super::write_window_rect(engine, rect_va, left, top, right, bottom)?;
    }

    let return_value = u64::from(success);
    ctx.finish(return_value)
}
/// Handles `USER32.dll!SetCursor`.
///
/// Returns the CALLING thread's previous cursor handle and records the new one
/// for that thread only (`SetCursor` sets the cursor shape for the current
/// thread). A `NULL` argument is the documented hide and the way SDL2 hides the
/// pointer, so the mirror rev bump here is what carries "the guest wants no
/// pointer" to the presenter.
pub fn handle_set_cursor(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let cursor_handle = read_arg(engine, ArgReg::Rcx, "SetCursor")?;

    let previous_cursor = state.set_active_cursor(cursor_handle);
    let hidden = state.cursor_hidden();
    state.window_state().touch_window_mirror();
    if cursor_handle != 0 {
        let image = state.window_state().icons.get(cursor_handle);
        state
            .present()
            .channel
            .set_cursor(super::stock_cursor_id(cursor_handle), image);
    }
    // Hovering changes the cursor without a repaint, so nothing else would
    // bring the host around to apply it.
    if cursor_handle != previous_cursor {
        crate::capability::PresentAccess::wake_presenter(state);
    }

    // The one place the guest's cursor intent becomes observable: a NULL
    // handle is SDL2 hiding the pointer (its `SDL_ShowCursor(0)` path) and a
    // real handle is it restoring the saved cursor.
    tracing::debug!(cursor_handle, previous_cursor, hidden, "SetCursor");

    ctx.finish(previous_cursor)
}
/// Handles `USER32.dll!GetCursor`.
///
/// The calling thread's current cursor handle; `NULL` when it selected none
/// (via `SetCursor(NULL)`) or never called `SetCursor` at all.
pub fn handle_get_cursor(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let state = &mut *ctx.state;
    let return_value = state.active_cursor();

    ctx.finish(return_value)
}
/// Handles `USER32.dll!ShowCursor`.
///
/// The documented display counter: `ShowCursor(TRUE)` increments,
/// `ShowCursor(FALSE)` decrements, the pointer is displayed while the count is
/// `>= 0`, and the new count is returned. Per-thread, like the thread cursor it
/// gates. This guest hides the pointer with `SetCursor(NULL)` instead, but the
/// counter is cheap and keeps the model complete for guests that use it.
pub fn handle_show_cursor(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let show = read_arg(engine, ArgReg::Rcx, "ShowCursor")?;

    // BOOL: any non-zero value increments the counter.
    let delta = if show == 0 { -1 } else { 1 };
    let count = state.adjust_cursor_show_count(delta);
    let hidden = state.cursor_hidden();
    state.window_state().touch_window_mirror();
    tracing::debug!(show, count, hidden, "ShowCursor");

    // `INT` return: the count in EAX, the way the codebase returns signed
    // 32-bit results (`0xFFFF_FFFF` for -1).
    ctx.finish(u64::from(count as u32))
}
/// Handles `USER32.dll!SetKeyboardState`.
pub fn handle_set_keyboard_state(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let keyboard_state_va = read_arg(engine, ArgReg::Rcx, "SetKeyboardState")?;

    let success = keyboard_state_va != 0;

    if success {
        let mut keys = [0_u8; 256];
        read_guest_bytes(engine, keyboard_state_va, &mut keys)
            .context("failed to read SetKeyboardState buffer")?;
        state.drain_key_writes();
        let unread = unread_keys(state);
        let stored = &mut state.window_state().keyboard_state;
        for (virtual_key, (slot, byte)) in stored.iter_mut().zip(keys).enumerate() {
            // The array is ahead of the messages: it has what the unread ones
            // are yet to change. Chromium reads the state and writes it back
            // on a shortcut, which would hold Ctrl down for good.
            if held_before(&unread, virtual_key).is_none() {
                *slot = byte;
            }
        }
    }

    let return_value = u64::from(success);

    ctx.finish(return_value)
}
/// Handles `USER32.dll!GetKeyboardState`.
pub fn handle_get_keyboard_state(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let keyboard_state_va = read_arg(engine, ArgReg::Rcx, "GetKeyboardState")?;

    let success = keyboard_state_va != 0;

    if success {
        let key_state = key_state_bytes(state);
        write_guest_bytes(engine, keyboard_state_va, &key_state)
            .context("failed to write GetKeyboardState buffer")?;
    }

    let return_value = u64::from(success);

    ctx.finish(return_value)
}
/// The 256-byte array `GetKeyboardState` hands the guest: the stored keyboard
/// rows, with the five mouse rows projected from the mirror's live `MK_*` mask.
///
/// Built as a copy so the stored array keeps exactly one meaning — real keys,
/// as the host key seam and `SetKeyboardState` write it — and the guest's view
/// of the mouse stays derived from the single host push (semantics documented
/// on [`key_state_byte`]).
fn key_state_bytes(state: &mut WinApiState) -> [u8; 256] {
    state.drain_key_writes();

    let mut array: [u8; 256] = state
        .window_state()
        .keyboard_state
        .deref()
        .try_into()
        .unwrap_or([0_u8; 256]);
    let unread = unread_keys(state);
    if !unread.is_empty() {
        for (virtual_key, byte) in array.iter_mut().enumerate() {
            if let Some(held) = held_before(&unread, virtual_key) {
                *byte = (*byte & 1) | (u8::from(held) << 7);
            }
        }
    }
    let mouse_buttons = state.mouse_buttons();
    for (vk, bit, _) in MOUSE_BUTTON_SLOTS {
        let slot = usize::from(vk);
        let Some(byte) = array.get_mut(slot) else {
            continue;
        };
        *byte = mouse_slot_byte(mouse_buttons, bit);
    }
    array
}
/// Handles `USER32.dll!GetKeyState`.
pub fn handle_get_key_state(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let state = &mut *ctx.state;
    let virtual_key_raw = read_arg(engine, ArgReg::Rcx, "GetKeyState")?;

    let virtual_key = usize::try_from(virtual_key_raw & 0xff)
        .context("GetKeyState virtual key does not fit usize")?;

    let key_state = match held_before(&unread_keys(state), virtual_key) {
        Some(held) => u8::from(held) << 7,
        None => key_state_byte(state, virtual_key),
    };

    // The key's byte, sign-extended: a held key is 0xFF80, not 0x8000. Qt tests
    // bit 7 of the result instead of its sign.
    let return_value = u64::from(i16::from(key_state.cast_signed()).cast_unsigned());

    ctx.finish(return_value)
}
/// The key messages the calling thread has not read yet, oldest first: the key,
/// and whether it was held before that message.
///
/// `GetKeyState` and `GetKeyboardState` answer as of the last message read.
/// Without this a guest that lags behind sees Ctrl already released when it
/// reads the `S` of a quick Ctrl+S.
fn unread_keys(state: &mut WinApiState) -> Vec<(u64, bool)> {
    /// `lParam` bit of a press that repeats: the key was already down.
    const PREVIOUS_DOWN: u64 = 1 << 30;
    let tid = state.kernel.threads.current_tid();
    let queue = state.lock_message_queue();
    let messages = queue.queues.messages(tid).iter();
    messages
        .filter_map(|message| {
            let held = match WinMsg::from(message.message) {
                WinMsg::WM_KEYDOWN | WinMsg::WM_SYSKEYDOWN => {
                    message.long_parameter & PREVIOUS_DOWN != 0
                }
                WinMsg::WM_KEYUP | WinMsg::WM_SYSKEYUP => true,
                _ => return None,
            };
            Some((message.word_parameter, held))
        })
        .collect()
}
/// Whether `virtual_key` was held before the first of the `unread` messages
/// about it; `None` when there is none.
fn held_before(unread: &[(u64, bool)], virtual_key: usize) -> Option<bool> {
    // Key messages name Shift, Ctrl and Alt without their side.
    let virtual_key = match virtual_key {
        0xA0 => 0x10,
        0xA2 => 0x11,
        0xA4 => 0x12,
        other => u64::try_from(other).ok()?,
    };
    let first = unread.iter().find(|(key, _)| *key == virtual_key);
    first.map(|(_, held)| *held)
}
/// The Windows semantics WIE implements for the three key-state readers that
/// carry mouse virtual-key slots — `GetKeyState`, `GetAsyncKeyState` and
/// `GetKeyboardState` — written down because each of the three documents a
/// different subset of the rule and none of them mentions the mouse.
///
/// **The array is the whole answer; the mask is never a per-thread copy.**
/// `GetKeyboardState` returns a `PBYTE` a guest indexes by virtual-key code,
/// and the mouse rows are ordinary rows of it. A guest polling a click with
/// `kbd[VK_LBUTTON] & 0x80` inside its message loop is the common idiom, so
/// those rows carry the live button state. Since the rows are projected from
/// the mirror on every read and never stored, the array, the single-key readers
/// and DirectInput's `GetDeviceState` cannot disagree: one host push, three
/// consistent views.
///
/// **The foreground-thread zero rule is deliberately not implemented.** All
/// three are documented to return zero when the calling thread is not the
/// foreground thread (i.e. has no keyboard focus). WIE has one input focus for
/// the whole guest — the winit window — and no per-thread keyboard state to
/// report, so the "calling thread" part of the rule has nothing to read.
/// Implementing the zero rule as "zero for any non-UI thread" would make a
/// worker thread that polls `GetKeyState(VK_LBUTTON)` read up, which is the
/// very divergence this projection removes, reintroduced under a new name. A
/// guest whose click detection breaks once it moves that poll off its UI thread
/// would break on real Windows too, where the same poll also requires the
/// focus — so the deviation is a missing *liveness* check, not a wrong *state*
/// report, and the state is the part that must be right.
///
/// **Toggle state stays 0 for mouse buttons.** `GetKeyState`'s low-order bit
/// reports the toggle state of Caps/Num/Scroll lock; a mouse button has no
/// toggle, so a held button is `0xFF80` and never `0xFF81`.
fn key_state_byte(state: &mut WinApiState, virtual_key: usize) -> u8 {
    // Host key writes reach the array first, so the two sources are read in
    // exactly one place and neither reader can forget a step.
    state.drain_key_writes();

    // The five mouse slots are derived from the presenter mirror's live `MK_*`
    // mask, never read out of the keyboard array: the host never wrote them, so
    // the array could only report them permanently up. A guest that pressed
    // `SetKeyboardState`'s mouse slots does not get a second voice either.
    if let Some(bit) = u8::try_from(virtual_key).ok().and_then(mouse_button_bit) {
        return mouse_slot_byte(state.mouse_buttons(), bit);
    }

    state.window_state().keyboard_state.get(virtual_key)
}

/// One keyboard-state byte for a mouse button, `0x80` down / `0` up, from the
/// mirror's `MK_*` mask.
fn mouse_slot_byte(mouse_buttons: u16, bit: u16) -> u8 {
    if mouse_buttons & bit == 0 { 0 } else { 0x80 }
}

/// Handles `USER32.dll!MapVirtualKeyA`.
///
/// `MapVirtualKeyW` delegates here: neither argument nor result is a character,
/// so the ANSI and Unicode variants are the same translation (winuser.h:5194
/// documents them identically).
pub fn handle_map_virtual_key_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let code = read_arg(engine, ArgReg::Rcx, "MapVirtualKeyA")?;

    let map_type = read_arg(engine, ArgReg::Rdx, "MapVirtualKeyA")?;

    ctx.finish(map_virtual_key(code, map_type))
}

/// The `MAPVK_*` translation both `MapVirtualKey` variants answer from, so they
/// cannot disagree — and so every scan code they return comes from
/// [`super::scancodes`], the tree's only scan-code table.
///
/// `MAPVK_*` type codes are winuser.h:5194-5235. A code the table does not name
/// answers 0 for every type, which is what Windows returns for an unknown
/// virtual key.
fn map_virtual_key(code: u64, map_type: u64) -> u64 {
    // Both arguments are UINT; the 64-bit registers arrive sign-agnostic.
    let code = code & u64::from(u32::MAX);

    match map_type {
        // MAPVK_VK_TO_VSC — the make code without the `E0` prefix. SDL2's
        // Windows backend builds its whole keymap from this call once per
        // virtual key, so a wrong answer here costs the guest every scan code
        // it will ever see in a `WM_KEY*` `lParam`.
        0 => vk_scan_code(code).map_or(0, |scan| u64::from(scan.make)),

        // MAPVK_VSC_TO_VK — no prefix is carried in `uCode`, so no key is
        // extended; the `E0` form is the `_EX` request below.
        1 => scan_code_virtual_key(code, false),

        // MAPVK_VK_TO_CHAR — the unshifted character.
        2 => vk_to_char(code),

        // MAPVK_VSC_TO_VK_EX — the caller may put the `E0` / `E1` prefix in the
        // high byte, so the low byte is the make code and any prefix marks the
        // key extended.
        3 => scan_code_virtual_key(code, code & 0xFF00 != 0),

        // MAPVK_VK_TO_VSC_EX — the make code with `0xE0` in the high byte when
        // extended: the exact form a guest re-feeds into a `WM_KEY*` `lParam`.
        4 => vk_scan_code(code).map_or(0, |scan| u64::from(scan.to_vsc_ex())),

        _ => 0,
    }
}

/// `MAPVK_VK_TO_VSC` / `_EX`: `uCode` narrowed to the virtual-key space and
/// looked up. Anything above a virtual key names no key.
fn vk_scan_code(code: u64) -> Option<ScanCode> {
    u16::try_from(code).ok().and_then(scan_code)
}

/// `MAPVK_VSC_TO_VK` / `_EX`: the virtual key a scan code names, or 0.
///
/// `Side::Left` answers for the three modifier pairs because a scan code alone
/// does not distinguish sides *except* through the `E0` prefix, which
/// [`virtual_key`] already keys on for right `Control` / `Alt`. Right `Shift`
/// (`0x36`) is the one code the left-hand probe cannot name.
fn scan_code_virtual_key(code: u64, extended: bool) -> u64 {
    let make = u8::try_from(code & 0xFF).unwrap_or(0);
    virtual_key(make, extended, Side::Left).map_or(0, u64::from)
}

/// Handles `USER32.dll!ToUnicode` and `ToUnicodeEx`: the character a key
/// produces under the key state the caller passes, on the en-US layout every
/// other keyboard API reports.
///
/// Chromium builds `KeyboardEvent.key` from this call; answering 0 makes every
/// key "Unidentified".
pub fn handle_to_unicode(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let capacity = crate::win64_args::arg(ctx.engine, 4)? & 0xffff_ffff;
    translate_key(ctx, capacity)
}

/// Handles `USER32.dll!ToAscii`: the same with a `WORD` for the character, which
/// on this layout is ASCII either way.
pub fn handle_to_ascii(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    translate_key(ctx, 1)
}

/// Handles the calls whose answer is always `FALSE` or `NULL`.
pub fn handle_answer_zero(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    ctx.finish(0)
}

/// Write the character of the key in RCX under the key state R8 points at to
/// the buffer in R9.
fn translate_key(ctx: &mut HandlerContext<'_>, capacity: u64) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let virtual_key = read_arg(engine, ArgReg::Rcx, "ToUnicode")? & 0xffff_ffff;
    let state_va = read_arg(engine, ArgReg::R8, "ToUnicode")?;
    let buffer_va = read_arg(engine, ArgReg::R9, "ToUnicode")?;
    let mut keys = [0_u8; 256];
    if state_va != 0 {
        engine
            .mem_read(state_va, &mut keys)
            .context("failed to read the ToUnicode key state")?;
    }
    let key = |vk: usize| keys.get(vk).copied().unwrap_or(0);
    let character = us_layout_char(
        virtual_key,
        key(VK_SHIFT) & 0x80 != 0,
        key(VK_CAPITAL) & 1 != 0,
        key(VK_CONTROL) & 0x80 != 0,
        key(VK_MENU) & 0x80 != 0,
    );
    let Some(character) = character.filter(|_| buffer_va != 0 && capacity != 0) else {
        return ctx.finish(0);
    };
    engine
        .mem_write(buffer_va, &u16::from(character).to_le_bytes())
        .context("failed to write the ToUnicode buffer")?;
    ctx.finish(1)
}

/// Handles `USER32.dll!VkKeyScanW`, `VkKeyScanA` and their `Ex` forms: the key
/// that types a character, with 1 above it for Shift and 2 for Control.
pub fn handle_vk_key_scan(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    let character = ctx.engine.read_rcx()? & 0xffff;
    ctx.finish(u64::from(key_for(character).unwrap_or(0xffff)))
}

/// Without the number pad, whose characters the main keys type too.
fn key_for(character: u64) -> Option<u16> {
    let character = u8::try_from(character).ok()?;
    let keys = (0x08..0x60_u16).chain(0xBA..=0xDE);
    let typed = |key, shift, control| {
        us_layout_char(u64::from(key), shift, false, control, false) == Some(character)
    };
    [
        (0, false, false),
        (0x100, true, false),
        (0x200, false, true),
    ]
    .into_iter()
    .find_map(|(above, shift, control)| {
        let key = keys.clone().find(|key| typed(*key, shift, control))?;
        Some(key | above)
    })
}

/// The US name of the key with this scan code.
fn key_name(scan_code: u8, extended: bool) -> Option<String> {
    const TYPED: &[(u8, &str)] = &[
        (0x02, "1234567890-="),
        (0x10, "QWERTYUIOP[]"),
        (0x1e, "ASDFGHJKL;'`"),
        (0x2b, "\\ZXCVBNM,./"),
    ];
    /// From `0x47` on, and what the gray keys next to them are.
    const NUMBER_PAD: [(&str, &str); 13] = [
        ("Num 7", "Home"),
        ("Num 8", "Up"),
        ("Num 9", "Page Up"),
        ("Num -", ""),
        ("Num 4", "Left"),
        ("Num 5", ""),
        ("Num 6", "Right"),
        ("Num +", ""),
        ("Num 1", "End"),
        ("Num 2", "Down"),
        ("Num 3", "Page Down"),
        ("Num 0", "Insert"),
        ("Num Del", "Delete"),
    ];
    let typed = TYPED.iter().find_map(|&(first, keys)| {
        let index = scan_code.checked_sub(first)?;
        keys.chars().nth(usize::from(index))
    });
    let name = match (scan_code, extended) {
        (0x35, true) => "Num /",
        _ if typed.is_some() => return typed.map(String::from),
        (0x01, _) => "Esc",
        (0x0e, _) => "Backspace",
        (0x0f, _) => "Tab",
        (0x1c, false) => "Enter",
        (0x1c, true) => "Num Enter",
        (0x1d, false) => "Ctrl",
        (0x1d, true) => "Right Ctrl",
        (0x2a, _) => "Shift",
        (0x36, _) => "Right Shift",
        (0x37, false) => "Num *",
        (0x37, true) => "Prnt Scrn",
        (0x38, false) => "Alt",
        (0x38, true) => "Right Alt",
        (0x39, _) => "Space",
        (0x3a, _) => "Caps Lock",
        (0x3b..=0x44, _) => return Some(format!("F{}", scan_code - 0x3a)),
        (0x45, false) => "Pause",
        (0x45, true) => "Num Lock",
        (0x46, _) => "Scroll Lock",
        (0x47..=0x53, _) => {
            let &(pad, gray) = NUMBER_PAD.get(usize::from(scan_code - 0x47))?;
            if extended { gray } else { pad }
        }
        (0x57 | 0x58, _) => return Some(format!("F{}", scan_code - 0x4c)),
        (0x5b, true) => "Left Windows",
        (0x5c, true) => "Right Windows",
        (0x5d, true) => "Application",
        _ => "",
    };
    Some(name).filter(|name| !name.is_empty()).map(String::from)
}

/// Handles `USER32.dll!GetKeyNameTextW(LONG, LPWSTR, int)`, whose first argument
/// is the one of a key message.
pub(super) fn handle_get_key_name_text_w(
    ctx: &mut HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let message = ctx.engine.read_rcx()?;
    let out = ctx.engine.read_rdx()?;
    let room = usize::try_from(ctx.engine.read_r8()? & 0x7fff_ffff)?;
    let scan_code = message.to_le_bytes()[2];
    let name = key_name(scan_code, message >> 24 & 1 != 0).unwrap_or_default();
    let length = name.len().min(room.saturating_sub(1));
    if out == 0 || room == 0 {
        return ctx.finish(0);
    }
    let units = name.encode_utf16().take(length).chain([0]);
    let bytes: Vec<u8> = units.flat_map(u16::to_le_bytes).collect();
    crate::guest_memory::write_bytes(ctx.engine, out, &bytes)?;
    ctx.finish(length as u64)
}

const VK_SHIFT: usize = 0x10;
const VK_CONTROL: usize = 0x11;
const VK_MENU: usize = 0x12;
const VK_CAPITAL: usize = 0x14;

/// The character `virtual_key` produces on the en-US layout, all of which are
/// ASCII, or `None` when it produces none.
fn us_layout_char(
    virtual_key: u64,
    shift: bool,
    caps: bool,
    control: bool,
    alt: bool,
) -> Option<u8> {
    let vk = u8::try_from(virtual_key).ok()?;
    if control {
        // Ctrl+letter is the control code; en-US has no AltGr characters.
        return (vk.is_ascii_uppercase() && !alt).then_some(vk & 0x1f);
    }
    let (plain, shifted) = match vk {
        // Backspace, Tab, Enter, Escape, Space.
        0x08 | 0x09 | 0x0D | 0x1B | b' ' => (vk, vk),
        b'A'..=b'Z' => {
            let lower = vk.to_ascii_lowercase();
            if caps { (vk, lower) } else { (lower, vk) }
        }
        b'0'..=b'9' => (
            vk,
            *b")!@#$%^&*(".get(usize::from(vk.saturating_sub(b'0')))?,
        ),
        // VK_NUMPAD0..=VK_NUMPAD9; with Shift they are the navigation keys.
        0x60..=0x69 => (vk.saturating_sub(0x30), vk.saturating_sub(0x30)),
        0x6A => (b'*', b'*'),
        0x6B => (b'+', b'+'),
        0x6D => (b'-', b'-'),
        0x6E => (b'.', b'.'),
        0x6F => (b'/', b'/'),
        0xBA => (b';', b':'),
        0xBB => (b'=', b'+'),
        0xBC => (b',', b'<'),
        0xBD => (b'-', b'_'),
        0xBE => (b'.', b'>'),
        0xBF => (b'/', b'?'),
        0xC0 => (b'`', b'~'),
        0xDB => (b'[', b'{'),
        0xDC | 0xE2 => (b'\\', b'|'),
        0xDD => (b']', b'}'),
        0xDE => (b'\'', b'"'),
        _ => return None,
    };
    Some(if shift { shifted } else { plain })
}

/// `MAPVK_VK_TO_CHAR`: the character the key produces with no modifier held, or
/// 0 when it produces none.
///
/// Windows answers upper case for letters and the ASCII digits as themselves,
/// and for the printable ASCII keys here that is the virtual-key code itself —
/// `VK_0`..`VK_9` are `'0'`..`'9'` and `VK_A`..`VK_Z` are `'A'`..`'Z'`, so the
/// identity is the real conversion for exactly those keys (plus `VK_SPACE`).
/// Outside them the identity would invent a character: `VK_LEFT` is `0x25`,
/// which is `'%'`, and Windows answers 0. So only those three groups are
/// accepted, and everything else — control keys, the editing and navigation
/// block, OEM punctuation (no US-layout glyph table here) — is 0.
fn vk_to_char(code: u64) -> u64 {
    let is_character =
        code == 0x20 || (0x30..=0x39).contains(&code) || (0x41..=0x5A).contains(&code);
    if is_character { code } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::{key_for, key_name, map_virtual_key, us_layout_char};

    #[test]
    fn us_layout_follows_the_modifiers() {
        let plain = |vk| us_layout_char(vk, false, false, false, false);
        let shifted = |vk| us_layout_char(vk, true, false, false, false);
        assert_eq!((plain(0x41), shifted(0x41)), (Some(b'a'), Some(b'A')));
        assert_eq!((plain(0x32), shifted(0x32)), (Some(b'2'), Some(b'@')));
        assert_eq!((plain(0xBF), shifted(0xBF)), (Some(b'/'), Some(b'?')));
        assert_eq!(us_layout_char(0x41, true, true, false, false), Some(b'a'));
        assert_eq!(us_layout_char(0x53, false, false, true, false), Some(0x13));
        assert_eq!(plain(0x25), None, "VK_LEFT is not '%'");
    }

    /// `MAPVK_*` type codes, spelled as a guest spells them.
    const VK_TO_VSC: u64 = 0;
    const VSC_TO_VK: u64 = 1;
    const VK_TO_CHAR: u64 = 2;
    const VSC_TO_VK_EX: u64 = 3;
    const VK_TO_VSC_EX: u64 = 4;

    #[test]
    fn map_virtual_key_translates_a_letter_both_ways() {
        // VK_Y is the key the DOOM Retro prompt waits for; 0x15 is its set-1
        // make code, and the round trip is what SDL2's keymap build needs.
        assert_eq!(map_virtual_key(0x59, VK_TO_VSC), 0x15, "VK_Y -> 0x15");
        assert_eq!(map_virtual_key(0x15, VSC_TO_VK), 0x59, "0x15 -> VK_Y");
        assert_eq!(
            map_virtual_key(0x15, VSC_TO_VK_EX),
            0x59,
            "a non-extended code has the same `_EX` answer"
        );
    }

    #[test]
    fn map_virtual_key_keeps_the_e0_prefix_for_extended_keys() {
        // VK_LEFT is `E0 4B`: the plain form drops the prefix, the `_EX` form
        // carries it in the high byte, and the reverse call sees it there.
        assert_eq!(map_virtual_key(0x25, VK_TO_VSC), 0x4B, "plain make code");
        assert_eq!(
            map_virtual_key(0x25, VK_TO_VSC_EX),
            0xE04B,
            "VK_LEFT -> 0xE04B"
        );
        assert_eq!(
            map_virtual_key(0xE04B, VSC_TO_VK_EX),
            0x25,
            "E0 4B -> VK_LEFT"
        );
        assert_eq!(
            map_virtual_key(0xE04B, VSC_TO_VK),
            0x64,
            "without `_EX` the prefix is not read: 0x4B is numpad 4"
        );
    }

    #[test]
    fn map_virtual_key_answers_zero_for_unknown_codes() {
        assert_eq!(map_virtual_key(0x00, VK_TO_VSC), 0, "no such virtual key");
        assert_eq!(map_virtual_key(0xFF, VK_TO_VSC), 0);
        assert_eq!(map_virtual_key(0x10_0000, VK_TO_VSC), 0, "above the table");
        assert_eq!(map_virtual_key(0x00, VSC_TO_VK), 0);
        assert_eq!(map_virtual_key(0xFF, VSC_TO_VK_EX), 0);
        assert_eq!(map_virtual_key(0xFF, VK_TO_VSC_EX), 0);
        assert_eq!(map_virtual_key(0x59, 5), 0, "an undocumented MAPVK_* type");
    }

    #[test]
    fn map_virtual_key_reads_a_character_only_where_the_vk_is_one() {
        assert_eq!(map_virtual_key(0x41, VK_TO_CHAR), 0x41, "VK_A -> 'A'");
        assert_eq!(map_virtual_key(0x5A, VK_TO_CHAR), 0x5A, "VK_Z -> 'Z'");
        assert_eq!(map_virtual_key(0x30, VK_TO_CHAR), 0x30, "VK_0 -> '0'");
        assert_eq!(map_virtual_key(0x39, VK_TO_CHAR), 0x39, "VK_9 -> '9'");
        assert_eq!(map_virtual_key(0x20, VK_TO_CHAR), 0x20, "VK_SPACE -> ' '");
        // `0x25` is `'%'` only by coincidence: VK_LEFT has no character.
        assert_eq!(map_virtual_key(0x25, VK_TO_CHAR), 0);
        assert_eq!(map_virtual_key(0x0D, VK_TO_CHAR), 0, "VK_RETURN");
        assert_eq!(map_virtual_key(0xBE, VK_TO_CHAR), 0, "VK_OEM_PERIOD");
    }

    #[test]
    fn a_character_has_its_key_and_modifiers() {
        let keys = [b'a', b'A', b'2', b'@', 0x13].map(|character| key_for(character.into()));
        assert_eq!(
            keys,
            [0x41, 0x141, 0x32, 0x132, 0x253].map(Some),
            "shift is 0x100, control 0x200"
        );
        assert_eq!(key_for(0xE9), None, "not on a US keyboard");
        assert_eq!(key_for(0x141), None);
    }

    #[test]
    fn keys_have_their_us_names() {
        let name = |scan_code, extended| key_name(scan_code, extended).unwrap_or_default();
        assert_eq!(name(0x1e, false), "A");
        assert_eq!([false, true].map(|gray| name(0x35, gray)), ["/", "Num /"]);
        assert_eq!(
            [false, true].map(|gray| name(0x47, gray)),
            ["Num 7", "Home"]
        );
        assert_eq!(
            [0x3b, 0x44, 0x57, 0x58].map(|key| name(key, false)),
            ["F1", "F10", "F11", "F12"]
        );
        assert_eq!(key_name(0x7f, false), None);
    }
}
