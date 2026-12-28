//! The `kernel32.dll` console API surface: mode words, code pages, titles,
//! `WriteConsole`/`ReadConsole`, and the terminators that only change the
//! frame boundary.
//!
//! This module used to be `kernel32::console`, which made `DllId::Console`'s
//! owner (`crate::console`) different from its callers (`crate::kernel32`) —
//! ADR-0005's second boundary error. It lives here now so owner and callers
//! agree, and every entry point takes a [`ConsoleCall`] instead of a whole
//! `HandlerContext`: the console capability is all these handlers may reach,
//! and the compiler enforces it.
//!
//! The cell/frame APIs are in [`super::cells`], the input-record APIs in
//! [`super::records`].

use anyhow::Context;

use crate::HandlerContext;
use crate::capability::{ConsoleAccess, ConsoleCall};
use crate::console::line_edit::Request;
use crate::console::stdin::{self, HostInput};
use crate::console::{
    self, CP_OEM_437, CP_UTF8, CP_WINDOWS_1252, ConsoleState, PRIMARY_BUFFER_HANDLE,
    VALID_INPUT_MODE, VALID_OUTPUT_MODE, codepage, host_term,
};
use crate::guest_memory::read_bytes as read_guest_bytes;
use crate::guest_string::read_ansi_bytes;
use crate::kernel32::{
    FAKE_STDERR_HANDLE, FAKE_STDIN_HANDLE, FAKE_STDOUT_HANDLE, INVALID_HANDLE_VALUE, Result,
    STD_ERROR_HANDLE_ID, STD_INPUT_HANDLE_ID, STD_OUTPUT_HANDLE_ID, WinApiHandlerResult, low_u32,
    read_guest_utf16_lossy, ret_bool_true, ret_u64, write_guest_u32,
};
use crate::win64_args::arg;

/// `ERROR_INVALID_HANDLE` — returned for console calls on a non-console handle.
const ERROR_INVALID_HANDLE: u32 = 6;

/// Fake `HWND` for `GetConsoleWindow`. Non-zero so `if (hwnd)` guards pass,
/// and outside the window-handle range `user32` hands out so it can never be
/// mistaken for a real emulated window.
const FAKE_CONSOLE_HWND: u64 = 0x0000_0000_6000_00F0;

/// True for the three fake std handles plus any allocated screen buffer.
fn is_console_output_handle(state: &ConsoleState, handle: u64) -> bool {
    handle == FAKE_STDOUT_HANDLE || handle == FAKE_STDERR_HANDLE || state.buffer(handle).is_some()
}

/// Map an output handle to the screen buffer it is bound to.
///
/// `STD_OUTPUT_HANDLE` and `STD_ERROR_HANDLE` are permanently bound to the
/// primary buffer. That binding is deliberate and matches Windows: a handle
/// refers to one specific screen buffer, and `SetConsoleActiveScreenBuffer`
/// changes only which buffer is *displayed*. Resolving stdout to "whichever
/// buffer is active" would break the standard double-buffering idiom, where a
/// game draws into the back buffer while stdout still names the front one.
pub fn buffer_handle_for(state: &ConsoleState, handle: u64) -> Option<u64> {
    if handle == FAKE_STDOUT_HANDLE || handle == FAKE_STDERR_HANDLE {
        return Some(PRIMARY_BUFFER_HANDLE);
    }
    state.buffer(handle).map(|_| handle)
}

/// Return `FALSE` with `SetLastError(ERROR_INVALID_HANDLE)`.
fn ret_invalid_handle(cx: &mut ConsoleCall<'_>, api: &str) -> Result<WinApiHandlerResult> {
    cx.state.set_process_last_error(ERROR_INVALID_HANDLE);
    ret_u64(cx.engine, 0, api)
}

/// Handles `KERNEL32.dll!GetStdHandle`.
///
/// The one console entry point that keeps a whole
/// [`HandlerContext`](crate::state::HandlerContext): it reads RCX and nothing
/// else — no state at all — but it returns through
/// [`HandlerContext::finish`], the dispatch tail that refreshes the
/// presenter-side window mirror. Narrowing it to a [`ConsoleCall`] would have
/// to reproduce that tail, which is exactly the kind of silent behaviour
/// difference a type-level change must not introduce.
pub fn handle_get_std_handle(
    ctx: &mut crate::state::HandlerContext<'_>,
) -> Result<WinApiHandlerResult> {
    let engine = &mut *ctx.engine;
    let std_handle_id_raw = engine
        .read_rcx()
        .context("failed to read RCX for GetStdHandle")?;

    let std_handle_id = low_u32(std_handle_id_raw, "GetStdHandle id")?;

    // A redirected std handle (`SetStdHandle`, or a `STARTUPINFO.hStd*` the child
    // inherited through `STARTF_USESTDHANDLES`) wins over the console defaults:
    // the guest's own `ReadFile`/`WriteFile` on that value then reaches the pipe
    // end the parent handed over.
    let redirected = ctx.state.ipc().std_handle(std_handle_id);
    let return_value = match std_handle_id {
        STD_INPUT_HANDLE_ID => redirected.unwrap_or(FAKE_STDIN_HANDLE),
        STD_OUTPUT_HANDLE_ID => redirected.unwrap_or(FAKE_STDOUT_HANDLE),
        STD_ERROR_HANDLE_ID => redirected.unwrap_or(FAKE_STDERR_HANDLE),
        // Microsoft Learn: invalid standard device → INVALID_HANDLE_VALUE.
        _ => INVALID_HANDLE_VALUE,
    };

    ctx.finish(return_value)
}

pub fn handle_get_console_mode(cx: &mut ConsoleCall<'_>) -> Result<WinApiHandlerResult> {
    let handle = cx.engine.read_rcx().context("GetConsoleMode RCX")?;
    let mode_va = cx.engine.read_rdx().context("GetConsoleMode RDX")?;
    if mode_va == 0 {
        return ret_invalid_handle(cx, "GetConsoleMode");
    }
    let is_pipe = console::input_is_pipe() && cx.state.console().pty.is_none();
    let mode = if handle == FAKE_STDIN_HANDLE && !is_pipe {
        cx.state.console().input_mode()
    } else if let Some(buffer) = buffer_handle_for(cx.state.console(), handle) {
        cx.state.console().output_mode(buffer)
    } else {
        return ret_invalid_handle(cx, "GetConsoleMode");
    };
    write_guest_u32(cx.engine, mode_va, mode)?;
    ret_bool_true(cx.engine, "GetConsoleMode")
}

pub fn handle_set_console_mode(cx: &mut ConsoleCall<'_>) -> Result<WinApiHandlerResult> {
    let handle = cx.engine.read_rcx().context("SetConsoleMode RCX")?;
    let requested = low_u32(
        cx.engine.read_rdx().context("SetConsoleMode RDX")?,
        "SetConsoleMode mode",
    )?;

    if handle == FAKE_STDIN_HANDLE {
        // Microsoft Learn: undefined bits fail the call outright rather than
        // being silently dropped, so a guest probing for VT support gets a
        // truthful answer.
        if requested & !VALID_INPUT_MODE != 0 {
            cx.state
                .set_process_last_error(crate::kernel32::ERROR_INVALID_PARAMETER);
            return ret_u64(cx.engine, 0, "SetConsoleMode");
        }
        let prev_mode = cx.state.console().input_mode();
        cx.state.console().set_input_mode(requested);
        apply_input_mode_to_host(cx.state.console());
        // Toggle xterm mouse reporting when the guest changes ENABLE_MOUSE_INPUT
        if (prev_mode ^ requested) & console::ENABLE_MOUSE_INPUT != 0 {
            crate::console::pump::set_mouse_reporting(
                cx.state.console(),
                requested & console::ENABLE_MOUSE_INPUT != 0,
            );
        }
        return ret_bool_true(cx.engine, "SetConsoleMode");
    }

    let Some(buffer) = buffer_handle_for(cx.state.console(), handle) else {
        return ret_invalid_handle(cx, "SetConsoleMode");
    };
    if requested & !VALID_OUTPUT_MODE != 0 {
        cx.state
            .set_process_last_error(crate::kernel32::ERROR_INVALID_PARAMETER);
        return ret_u64(cx.engine, 0, "SetConsoleMode");
    }
    cx.state.console().set_output_mode(buffer, requested);
    ret_bool_true(cx.engine, "SetConsoleMode")
}

/// Push the guest's input mode down to the host terminal.
///
/// Windows expresses "give me raw keystrokes" as clearing `ENABLE_LINE_INPUT`;
/// the Unix equivalent is cbreak mode. Echo maps directly, and
/// `ENABLE_PROCESSED_INPUT` decides whether Ctrl+C stays a signal or arrives as
/// a key event.
pub fn apply_input_mode_to_host(state: &ConsoleState) {
    if state.pty.is_some() {
        return;
    }
    let line_mode = state.input_mode() & console::ENABLE_LINE_INPUT != 0;
    let echo = state.input_mode() & console::ENABLE_ECHO_INPUT != 0;
    if line_mode && echo {
        // Cooked mode is applied by the next line read instead. Wine's `_getch`
        // flips the mode around every key, and keys typed in between must not
        // echo over the guest's screen.
        return;
    }
    let processed = state.input_mode() & console::ENABLE_PROCESSED_INPUT != 0;
    host_term::enter_raw(processed);
}

/// Cap on a console title read from guest memory (bytes or UTF-16 units).
const MAX_CONSOLE_TITLE: usize = 1024;

/// `CONSOLE_SCREEN_BUFFER_INFO` field offsets (wincon.h, Win64). The struct
/// is 22 bytes on disk; the writer pads to [`CSBI_SIZE`] so short guest
/// stacks stay safe.
const CSBI_SIZE_X: usize = 0;
const CSBI_SIZE_Y: usize = 2;
const CSBI_CURSOR_X: usize = 4;
const CSBI_CURSOR_Y: usize = 6;
const CSBI_ATTRIBUTES: usize = 8;
const CSBI_WINDOW_LEFT: usize = 10;
const CSBI_WINDOW_TOP: usize = 12;
const CSBI_WINDOW_RIGHT: usize = 14;
const CSBI_WINDOW_BOTTOM: usize = 16;
const CSBI_MAX_SIZE_X: usize = 18;
const CSBI_MAX_SIZE_Y: usize = 20;
/// Padded byte size of `CONSOLE_SCREEN_BUFFER_INFO`.
const CSBI_SIZE: usize = 24;

pub fn handle_get_console_screen_buffer_info(
    cx: &mut ConsoleCall<'_>,
) -> Result<WinApiHandlerResult> {
    let handle = cx
        .engine
        .read_rcx()
        .context("GetConsoleScreenBufferInfo RCX")?;
    let info_va = cx
        .engine
        .read_rdx()
        .context("GetConsoleScreenBufferInfo RDX")?;
    if info_va == 0 {
        return ret_invalid_handle(cx, "GetConsoleScreenBufferInfo");
    }
    let Some(buffer_handle) = buffer_handle_for(cx.state.console(), handle) else {
        return ret_invalid_handle(cx, "GetConsoleScreenBufferInfo");
    };
    // Adopt any terminal resize that happened since the last call, so a guest
    // that sizes its playfield from this struct tracks the real window.
    cx.state.console().sync_window_size();
    let shared_cursor = cx.state.console().pty.as_ref().map(|pty| pty.cursor());

    let Some(buffer) = cx.state.console().buffer(buffer_handle) else {
        return ret_invalid_handle(cx, "GetConsoleScreenBufferInfo");
    };
    let columns = buffer.width;
    let rows = buffer.height;
    let cursor = shared_cursor.unwrap_or(buffer.cursor);
    let attributes = buffer.attributes;

    // CONSOLE_SCREEN_BUFFER_INFO is 22 bytes; pad to 24 so short stacks stay safe.
    // COORD dwSize {X,Y} at 0; COORD dwCursorPosition at 4; WORD wAttributes at 8;
    // SMALL_RECT srWindow at 10; COORD dwMaximumWindowSize at 18.
    let mut csbi_bytes = [0_u8; CSBI_SIZE];
    write_le_u16(&mut csbi_bytes, CSBI_SIZE_X, columns);
    write_le_u16(&mut csbi_bytes, CSBI_SIZE_Y, rows);
    write_le_i16(&mut csbi_bytes, CSBI_CURSOR_X, cursor.x);
    write_le_i16(&mut csbi_bytes, CSBI_CURSOR_Y, cursor.y);
    write_le_u16(&mut csbi_bytes, CSBI_ATTRIBUTES, attributes);
    // srWindow is inclusive on all four edges.
    write_le_u16(&mut csbi_bytes, CSBI_WINDOW_LEFT, 0);
    write_le_u16(&mut csbi_bytes, CSBI_WINDOW_TOP, 0);
    write_le_u16(
        &mut csbi_bytes,
        CSBI_WINDOW_RIGHT,
        columns.saturating_sub(1),
    );
    write_le_u16(&mut csbi_bytes, CSBI_WINDOW_BOTTOM, rows.saturating_sub(1));
    write_le_u16(&mut csbi_bytes, CSBI_MAX_SIZE_X, columns);
    write_le_u16(&mut csbi_bytes, CSBI_MAX_SIZE_Y, rows);
    cx.engine
        .mem_write(info_va, &csbi_bytes)
        .context("GetConsoleScreenBufferInfo write")?;
    ret_bool_true(cx.engine, "GetConsoleScreenBufferInfo")
}

fn write_le_u16(record_bytes: &mut [u8; CSBI_SIZE], offset: usize, value: u16) {
    if let Some(slot) = record_bytes.get_mut(offset..offset.saturating_add(2)) {
        slot.copy_from_slice(&value.to_le_bytes());
    }
}

fn write_le_i16(record_bytes: &mut [u8; CSBI_SIZE], offset: usize, value: i16) {
    write_le_u16(
        record_bytes,
        offset,
        u16::from_ne_bytes(value.to_ne_bytes()),
    );
}

/// Shared body of `WriteConsoleW` / `WriteConsoleA`.
///
/// Win64 ABI: `hConsoleOutput`, `lpBuffer`, `nNumberOfCharsToWrite`,
/// `lpNumberOfCharsWritten`, `lpReserved` (stack).
fn write_console(cx: &mut ConsoleCall<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let api = if wide {
        "WriteConsoleW"
    } else {
        "WriteConsoleA"
    };
    let handle = cx.engine.read_rcx().context("WriteConsole RCX")?;
    let buffer_va = cx.engine.read_rdx().context("WriteConsole RDX")?;
    let count = low_u32(
        cx.engine.read_r8().context("WriteConsole R8")?,
        "WriteConsole count",
    )?;
    let written_va = cx.engine.read_r9().context("WriteConsole R9")?;

    if !is_console_output_handle(cx.state.console(), handle) {
        return ret_invalid_handle(cx, api);
    }

    let count_usize = usize::try_from(count).unwrap_or(0);
    let units: Vec<u16> = if buffer_va == 0 || count_usize == 0 {
        Vec::new()
    } else if wide {
        let byte_len = count_usize.saturating_mul(2);
        let mut bytes = vec![0_u8; byte_len];
        read_guest_bytes(cx.engine, buffer_va, &mut bytes).context("WriteConsoleW guest buffer")?;
        bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| {
                u16::from_le_bytes([
                    pair.first().copied().unwrap_or(0),
                    pair.get(1).copied().unwrap_or(0),
                ])
            })
            .collect()
    } else {
        let mut bytes = vec![0_u8; count_usize];
        read_guest_bytes(cx.engine, buffer_va, &mut bytes).context("WriteConsoleA guest buffer")?;
        let code_page = cx.state.console().output_code_page;
        codepage::decode_to_units(code_page, &bytes)
    };

    emit_console_text(cx, handle, &units);

    if written_va != 0 {
        write_guest_u32(cx.engine, written_va, count)?;
    }
    ret_bool_true(cx.engine, api)
}

/// Send decoded text to the terminal and advance the tracked cursor.
///
/// In Stream mode the bytes go straight out, which preserves any VT escapes the
/// guest emits itself. In Cells mode the text is folded into the grid instead,
/// so it participates in the next diff rather than fighting it.
fn emit_console_text(cx: &mut ConsoleCall<'_>, handle: u64, units: &[u16]) {
    if units.is_empty() {
        return;
    }
    let Some(buffer_handle) = buffer_handle_for(cx.state.console(), handle) else {
        return;
    };
    // The grid is updated in both modes so cell reads see this text. Only a
    // guest that has not switched to the cell APIs also streams the bytes:
    // nothing repaints the grid for it.
    fold_text_into_grid(cx.state.console(), buffer_handle, units);
    let console = cx.state.console();
    if console.render_mode == console::RenderMode::Stream {
        console
            .stream_buf
            .extend_from_slice(String::from_utf16_lossy(units).as_bytes());
    }
    console.needs_flush = true;
    if console.pty.is_some() {
        // The terminal draws frames itself, and the other programs of the
        // console write to it too.
        console.flush_stream_output();
    }
}

#[cfg(unix)]
#[allow(dead_code)]
fn write_host_stderr(bytes: &[u8]) {
    crate::console::host_term::write_all_fd(libc::STDERR_FILENO, bytes);
}

#[cfg(not(unix))]
#[allow(dead_code)]
fn write_host_stderr(bytes: &[u8]) {
    use std::io::Write;
    drop(std::io::stderr().write_all(bytes));
}

/// Track where the cursor ends up after streaming `units` to the terminal.
///
/// Models the four control characters a console interprets plus wrapping. It is
/// deliberately not a VT parser — escape sequences are handled by
/// [`ConsoleState::note_stream_escape`] marking the position unknown.
#[allow(dead_code)]
fn advance_tracked_cursor(state: &mut ConsoleState, buffer_handle: u64, units: &[u16]) {
    let Some(buffer) = state.buffer_mut(buffer_handle) else {
        return;
    };
    let width = i16::try_from(buffer.width).unwrap_or(i16::MAX).max(1);
    let height = i16::try_from(buffer.height).unwrap_or(i16::MAX).max(1);
    for &unit in units {
        match unit {
            0x0A => {
                buffer.cursor.x = 0;
                buffer.cursor.y = buffer.cursor.y.saturating_add(1);
            }
            0x0D => buffer.cursor.x = 0,
            0x08 => buffer.cursor.x = buffer.cursor.x.saturating_sub(1),
            0x09 => {
                let next_stop = buffer.cursor.x.saturating_add(8) & !7;
                buffer.cursor.x = next_stop.min(width.saturating_sub(1));
            }
            _ => {
                buffer.cursor.x = buffer.cursor.x.saturating_add(1);
                if buffer.cursor.x >= width {
                    buffer.cursor.x = 0;
                    buffer.cursor.y = buffer.cursor.y.saturating_add(1);
                }
            }
        }
        if buffer.cursor.y >= height {
            buffer.cursor.y = height.saturating_sub(1);
            buffer.scroll_up();
        }
    }
}

/// Apply stream text to the cell grid at the cursor (Cells mode only).
/// Fold decoded text into the grid, interpreting CSI cursor positioning
/// and clear-screen escapes so programs using Ansi via WriteConsole
/// (like the snake game's `\033[H\033[2JScore:...`) render correctly.
pub fn fold_text_into_grid(state: &mut ConsoleState, buffer_handle: u64, units: &[u16]) {
    let Some(buffer) = state.buffer_mut(buffer_handle) else {
        return;
    };
    let attributes = buffer.attributes;
    let width = i16::try_from(buffer.width).unwrap_or(i16::MAX).max(1);
    let height = i16::try_from(buffer.height).unwrap_or(i16::MAX).max(1);

    // Simple CSI sequence parser state.
    let mut i = 0;
    while i < units.len() {
        let unit = units[i];
        // ESC (0x1B) starts an escape sequence.
        if unit == 0x1B && i + 1 < units.len() && units[i + 1] == u16::from(b'[') {
            i += 2; // skip ESC + '['
            if i < units.len()
                && units[i] == u16::from(b'2')
                && i + 1 < units.len()
                && units[i + 1] == u16::from(b'J')
            {
                // \033[2J — clear entire screen
                for cell in buffer.cells.iter_mut() {
                    *cell = console::CharInfo {
                        unit: u16::from(b' '),
                        attributes,
                    };
                }
                i += 2;
                continue;
            }
            if i < units.len() && units[i] == u16::from(b'J') {
                // \033[J or \033[0J — clear from cursor to end
                if let Some(start) = buffer.index_of(buffer.cursor.x, buffer.cursor.y) {
                    for cell in buffer.cells.get_mut(start..).unwrap_or(&mut []) {
                        *cell = console::CharInfo {
                            unit: u16::from(b' '),
                            attributes,
                        };
                    }
                }
                i += 1;
                continue;
            }
            if i < units.len()
                && units[i] == u16::from(b'1')
                && i + 1 < units.len()
                && units[i + 1] == u16::from(b'J')
            {
                // \033[1J — clear from start to cursor
                if let Some(end) = buffer.index_of(buffer.cursor.x, buffer.cursor.y) {
                    for cell in buffer.cells.get_mut(..=end).unwrap_or(&mut []) {
                        *cell = console::CharInfo {
                            unit: u16::from(b' '),
                            attributes,
                        };
                    }
                }
                i += 2;
                continue;
            }
            if i < units.len() && units[i] == u16::from(b'H') {
                // \033[H — cursor home (1,1 → 0,0)
                buffer.cursor.x = 0;
                buffer.cursor.y = 0;
                i += 1;
                continue;
            }
            if i + 1 < units.len() && units[i + 1] == u16::from(b'H') {
                // \033[<row>;<col>H — cursor position (1-based)
                // Parse row and col from params before H
                // We handle single-digit positions (enough for the snake game's 20x30)
                let ch = char::from_u32(u32::from(units[i])).unwrap_or(' ');
                let ch2 = char::from_u32(u32::from(units[i + 1])).unwrap_or(' ');
                if ch.is_ascii_digit() && ch2 == 'H' {
                    let row = ch.to_digit(10).unwrap_or(1).saturating_sub(1) as i16;
                    buffer.cursor.y = row.max(0).min(height.saturating_sub(1));
                    buffer.cursor.x = 0;
                    i += 2;
                    continue;
                }
            }
            // Unknown escape — skip to the final byte (letter).
            while i < units.len() {
                let character = char::from_u32(u32::from(units[i])).unwrap_or(' ');
                if character.is_ascii_uppercase() || character.is_ascii_lowercase() {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        // Regular character or control code.
        match unit {
            0x0A => {
                buffer.cursor.x = 0;
                buffer.cursor.y = buffer.cursor.y.saturating_add(1);
            }
            0x0D => buffer.cursor.x = 0,
            0x08 => buffer.cursor.x = buffer.cursor.x.saturating_sub(1),
            0x09 => {
                let next_stop = buffer.cursor.x.saturating_add(8) & !7;
                buffer.cursor.x = next_stop.min(width.saturating_sub(1));
            }
            _ => {
                if let Some(index) = buffer.index_of(buffer.cursor.x, buffer.cursor.y)
                    && let Some(cell) = buffer.cells.get_mut(index)
                {
                    *cell = console::CharInfo { unit, attributes };
                }
                buffer.cursor.x = buffer.cursor.x.saturating_add(1);
                if buffer.cursor.x >= width {
                    buffer.cursor.x = 0;
                    buffer.cursor.y = buffer.cursor.y.saturating_add(1);
                }
            }
        }
        if buffer.cursor.y >= height {
            buffer.cursor.y = height.saturating_sub(1);
            buffer.scroll_up();
        }
        i += 1;
    }
}

pub fn handle_write_console_w(cx: &mut ConsoleCall<'_>) -> Result<WinApiHandlerResult> {
    write_console(cx, true)
}

pub fn handle_write_console_a(cx: &mut ConsoleCall<'_>) -> Result<WinApiHandlerResult> {
    write_console(cx, false)
}

/// Buffer CRT `fputs` output through the console module so it flushes
/// atomically on `Sleep` (or `_getch`), rather than writing directly to
/// the host fd. This eliminates flicker from per-write rendering.
///
/// Takes the console capability, not a context: the `ucrt` printf family is
/// the caller and it has no business reaching past the console to write a
/// frame.
pub fn emit_text_from_bytes(access: &mut dyn ConsoleAccess, bytes: &[u8]) {
    let console = access.console();
    console.stream_buf.extend_from_slice(bytes);
    console.needs_flush = true;
}

/// Shared body of `ReadConsoleW` / `ReadConsoleA`.
///
/// Win64 ABI: `hConsoleInput`, `lpBuffer`, `nNumberOfCharsToRead`,
/// `lpNumberOfCharsRead`, `pInputControl` (stack).
///
/// Only line input is implemented here; character-at-a-time reads arrive with
/// Tier 2's `ReadConsoleInput`, which is the API programs actually use once
/// they clear `ENABLE_LINE_INPUT`.
fn read_console(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let cx = &mut ctx.console();
    let api = if wide { "ReadConsoleW" } else { "ReadConsoleA" };
    let handle = cx.engine.read_rcx().context("ReadConsole RCX")?;
    let buffer_va = cx.engine.read_rdx().context("ReadConsole RDX")?;
    let capacity = low_u32(
        cx.engine.read_r8().context("ReadConsole R8")?,
        "ReadConsole capacity",
    )?;
    let read_va = cx.engine.read_r9().context("ReadConsole R9")?;

    if handle != FAKE_STDIN_HANDLE {
        return ret_invalid_handle(cx, api);
    }
    let capacity_usize = usize::try_from(capacity).unwrap_or(0);
    if buffer_va == 0 || capacity_usize == 0 {
        if read_va != 0 {
            write_guest_u32(cx.engine, read_va, 0)?;
        }
        return ret_bool_true(cx.engine, api);
    }

    // Reuse the existing stdin buffer so ReadConsole and ReadFile on the same
    // handle stay in step — a program may mix them across its lifetime.
    if cx.state.stdin_available() == 0 {
        cx.state.flush_console();
        let console = cx.state.console();
        // The host terminal's reads are by the line whatever the mode.
        let raw = console.pty.is_some() && console.input_mode() & console::ENABLE_LINE_INPUT == 0;
        let control_va = arg(cx.engine, 4)?;
        let request = if wide && control_va != 0 {
            read_control(cx.engine, control_va, buffer_va, capacity)?
        } else {
            Request::default()
        };
        return stdin::refill(
            ctx,
            raw,
            request,
            if wide { after_refill_w } else { after_refill_a },
        );
    }
    take_console_chars(ctx, wide)
}

/// `CONSOLE_READCONSOLE_CONTROL`: `ULONG nLength, nInitialChars,
/// dwCtrlWakeupMask, dwControlKeyState`. The initial characters are in the
/// caller's buffer.
fn read_control(
    engine: &mut dyn wie_cpu::CpuEngine,
    control_va: u64,
    buffer_va: u64,
    capacity: u32,
) -> Result<Request> {
    let mut control = [0_u8; 12];
    engine.mem_read(control_va, &mut control)?;
    let (fields, _) = control.as_chunks::<4>();
    let field = |at: usize| fields.get(at).map_or(0, |bytes| u32::from_le_bytes(*bytes));
    let initial = usize::try_from(field(1).min(capacity))?;
    let mut bytes = vec![0_u8; initial.saturating_mul(2)];
    engine.mem_read(buffer_va, &mut bytes)?;
    let (units, _) = bytes.as_chunks::<2>();
    let units: Vec<u16> = units.iter().map(|unit| u16::from_le_bytes(*unit)).collect();
    Ok(Request {
        initial: String::from_utf16_lossy(&units),
        wakeup: field(2),
        ..Request::default()
    })
}

fn after_refill_w(ctx: &mut HandlerContext<'_>, input: HostInput) -> Result<WinApiHandlerResult> {
    let control_va = arg(ctx.engine, 4)?;
    if control_va != 0 {
        let keys = ctx.state.console().control_keys;
        write_guest_u32(ctx.engine, control_va.wrapping_add(12), keys)?;
    }
    after_refill(ctx, &input, true)
}

fn after_refill_a(ctx: &mut HandlerContext<'_>, input: HostInput) -> Result<WinApiHandlerResult> {
    after_refill(ctx, &input, false)
}

fn after_refill(
    ctx: &mut HandlerContext<'_>,
    input: &HostInput,
    wide: bool,
) -> Result<WinApiHandlerResult> {
    match input {
        HostInput::Failed => {
            ctx.state.set_last_error(crate::kernel32::ERROR_READ_FAULT);
            return ctx.finish(0);
        }
        // As on Windows: a successful read of nothing.
        HostInput::Interrupted => ctx
            .state
            .set_last_error(crate::kernel32::ERROR_OPERATION_ABORTED),
        HostInput::Bytes(_) | HostInput::Eof => {}
    }
    take_console_chars(ctx, wide)
}

/// Hand the guest what the stdin buffer has for its `ReadConsole`.
fn take_console_chars(ctx: &mut HandlerContext<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let api = if wide { "ReadConsoleW" } else { "ReadConsoleA" };
    let cx = &mut ctx.console();
    let buffer_va = cx.engine.read_rdx().context("ReadConsole RDX")?;
    let capacity = low_u32(
        cx.engine.read_r8().context("ReadConsole R8")?,
        "ReadConsole capacity",
    )?;
    let capacity_usize = usize::try_from(capacity).unwrap_or(0);
    let read_va = cx.engine.read_r9().context("ReadConsole R9")?;

    let written = if wide {
        let mut units: Vec<u16> = Vec::new();
        // Whole characters: the terminal's text is UTF-8.
        while units.len() < capacity_usize {
            let mut character = cx.state.stdin_take(1);
            let Some(&first) = character.first() else {
                break;
            };
            let more = console::input::utf8_width(first).saturating_sub(1);
            character.extend(cx.state.stdin_take(more));
            units.extend(String::from_utf8_lossy(&character).encode_utf16());
        }
        units.truncate(capacity_usize);
        let mut bytes = Vec::with_capacity(units.len().saturating_mul(2));
        for unit in &units {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        cx.engine
            .mem_write(buffer_va, &bytes)
            .context("ReadConsoleW guest buffer")?;
        u32::try_from(units.len()).unwrap_or(0)
    } else {
        let chunk = cx.state.stdin_take(capacity_usize);
        cx.engine
            .mem_write(buffer_va, &chunk)
            .context("ReadConsoleA guest buffer")?;
        u32::try_from(chunk.len()).unwrap_or(0)
    };

    if read_va != 0 {
        write_guest_u32(cx.engine, read_va, written)?;
    }
    ret_bool_true(cx.engine, api)
}

pub fn handle_read_console_w(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    read_console(ctx, true)
}

pub fn handle_read_console_a(ctx: &mut HandlerContext<'_>) -> Result<WinApiHandlerResult> {
    read_console(ctx, false)
}

/// Code pages the console accepts. Anything else fails, as on Windows without
/// the matching NLS data installed.
fn is_supported_code_page(code_page: u32) -> bool {
    matches!(code_page, CP_OEM_437 | CP_WINDOWS_1252 | CP_UTF8)
}

pub fn handle_get_console_cp(cx: &mut ConsoleCall<'_>) -> Result<WinApiHandlerResult> {
    let value = u64::from(cx.state.console().input_code_page);
    ret_u64(cx.engine, value, "GetConsoleCP")
}

pub fn handle_get_console_output_cp(cx: &mut ConsoleCall<'_>) -> Result<WinApiHandlerResult> {
    let value = u64::from(cx.state.console().output_code_page);
    ret_u64(cx.engine, value, "GetConsoleOutputCP")
}

pub fn handle_set_console_cp(cx: &mut ConsoleCall<'_>) -> Result<WinApiHandlerResult> {
    let code_page = low_u32(
        cx.engine.read_rcx().context("SetConsoleCP RCX")?,
        "SetConsoleCP",
    )?;
    if !is_supported_code_page(code_page) {
        cx.state
            .set_process_last_error(crate::kernel32::ERROR_INVALID_PARAMETER);
        return ret_u64(cx.engine, 0, "SetConsoleCP");
    }
    cx.state.console().input_code_page = code_page;
    ret_bool_true(cx.engine, "SetConsoleCP")
}

pub fn handle_set_console_output_cp(cx: &mut ConsoleCall<'_>) -> Result<WinApiHandlerResult> {
    let code_page = low_u32(
        cx.engine.read_rcx().context("SetConsoleOutputCP RCX")?,
        "SetConsoleOutputCP",
    )?;
    if !is_supported_code_page(code_page) {
        cx.state
            .set_process_last_error(crate::kernel32::ERROR_INVALID_PARAMETER);
        return ret_u64(cx.engine, 0, "SetConsoleOutputCP");
    }
    cx.state.console().output_code_page = code_page;
    ret_bool_true(cx.engine, "SetConsoleOutputCP")
}

/// `GetCurrentConsoleFontEx(hConsoleOutput, bMaximumWindow, lpConsoleCurrentFontEx)`:
/// the TrueType font a new Windows console has. The host's terminal draws the
/// text, in a font of its own.
pub fn handle_get_current_console_font_ex(cx: &mut ConsoleCall<'_>) -> Result<WinApiHandlerResult> {
    /// `sizeof(CONSOLE_FONT_INFOEX)`: `cbSize`, `nFont`, `dwFontSize`,
    /// `FontFamily`, `FontWeight`, `FaceName[32]`.
    const SIZE: u32 = 84;
    /// `TMPF_TRUETYPE | TMPF_VECTOR | FF_MODERN`.
    const FAMILY: u32 = 0x36;
    const WEIGHT: u32 = 400;
    let info_va = cx.engine.read_r8()?;
    let mut info = Vec::new();
    for field in [SIZE, 0, 16 << 16 | 8, FAMILY, WEIGHT] {
        info.extend_from_slice(&field.to_le_bytes());
    }
    info.extend("Consolas\0".encode_utf16().flat_map(u16::to_le_bytes));
    info.resize(usize::try_from(SIZE)?, 0);
    cx.engine
        .mem_write(info_va, &info)
        .context("failed to write CONSOLE_FONT_INFOEX")?;
    ret_bool_true(cx.engine, "GetCurrentConsoleFontEx")
}

/// `SetConsoleTitleA` / `SetConsoleTitleW`.
///
/// Forwarded to the terminal as `OSC 2` so the window title actually changes,
/// which is what the guest asked for.
fn set_console_title(cx: &mut ConsoleCall<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let api = if wide {
        "SetConsoleTitleW"
    } else {
        "SetConsoleTitleA"
    };
    let title_va = cx.engine.read_rcx().context("SetConsoleTitle RCX")?;
    let title = if title_va == 0 {
        String::new()
    } else if wide {
        read_guest_utf16_lossy(cx.engine, title_va, MAX_CONSOLE_TITLE)?
    } else {
        let bytes = read_ansi_bytes(cx.engine, title_va, MAX_CONSOLE_TITLE)?;
        let code_page = cx.state.console().output_code_page;
        codepage::units_to_host_utf8(&codepage::decode_to_units(code_page, &bytes))
    };

    // Strip control characters: an OSC string is terminated by BEL, so a title
    // containing one would leave the rest of the sequence on screen as text.
    let sanitised: String = title.chars().filter(|ch| !ch.is_control()).collect();
    let console = cx.state.console();
    console.write_sequence(&format!("\u{1b}]2;{sanitised}\u{7}"));
    console.title = title;
    ret_bool_true(cx.engine, api)
}

pub fn handle_set_console_title_w(cx: &mut ConsoleCall<'_>) -> Result<WinApiHandlerResult> {
    set_console_title(cx, true)
}

pub fn handle_set_console_title_a(cx: &mut ConsoleCall<'_>) -> Result<WinApiHandlerResult> {
    set_console_title(cx, false)
}

/// `GetConsoleTitleA` / `GetConsoleTitleW` — returns the length in characters,
/// excluding the terminator, and 0 on failure.
fn get_console_title(cx: &mut ConsoleCall<'_>, wide: bool) -> Result<WinApiHandlerResult> {
    let api = if wide {
        "GetConsoleTitleW"
    } else {
        "GetConsoleTitleA"
    };
    let buffer_va = cx.engine.read_rcx().context("GetConsoleTitle RCX")?;
    let capacity = low_u32(
        cx.engine.read_rdx().context("GetConsoleTitle RDX")?,
        "GetConsoleTitle size",
    )?;
    let capacity_usize = usize::try_from(capacity).unwrap_or(0);
    if buffer_va == 0 || capacity_usize == 0 {
        return ret_u64(cx.engine, 0, api);
    }

    let title = cx.state.console().title.clone();
    let written = if wide {
        let mut units: Vec<u16> = title.encode_utf16().collect();
        units.truncate(capacity_usize.saturating_sub(1));
        let count = units.len();
        units.push(0);
        let mut bytes = Vec::with_capacity(units.len().saturating_mul(2));
        for unit in &units {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        cx.engine
            .mem_write(buffer_va, &bytes)
            .context("GetConsoleTitleW write")?;
        count
    } else {
        let code_page = cx.state.console().output_code_page;
        let units: Vec<u16> = title.encode_utf16().collect();
        let mut bytes = codepage::encode_from_units(code_page, &units);
        bytes.truncate(capacity_usize.saturating_sub(1));
        let count = bytes.len();
        bytes.push(0);
        cx.engine
            .mem_write(buffer_va, &bytes)
            .context("GetConsoleTitleA write")?;
        count
    };
    ret_u64(cx.engine, u64::try_from(written).unwrap_or(0), api)
}

pub fn handle_get_console_title_w(cx: &mut ConsoleCall<'_>) -> Result<WinApiHandlerResult> {
    get_console_title(cx, true)
}

pub fn handle_get_console_title_a(cx: &mut ConsoleCall<'_>) -> Result<WinApiHandlerResult> {
    get_console_title(cx, false)
}

/// `AllocConsole` — WIE always has a console, so this succeeds without work.
pub fn handle_alloc_console(cx: &mut ConsoleCall<'_>) -> Result<WinApiHandlerResult> {
    ret_bool_true(cx.engine, "AllocConsole")
}

/// `GetConsoleWindow` — a non-NULL pseudo-`HWND`.
///
/// Returning NULL would tell the guest it has no console at all, which sends
/// some programs down a "reattach or bail" path.
pub fn handle_get_console_window(cx: &mut ConsoleCall<'_>) -> Result<WinApiHandlerResult> {
    ret_u64(cx.engine, FAKE_CONSOLE_HWND, "GetConsoleWindow")
}

/// `GetLargestConsoleWindowSize` — returns a packed `COORD` in EAX.
pub fn handle_get_largest_console_window_size(
    cx: &mut ConsoleCall<'_>,
) -> Result<WinApiHandlerResult> {
    let _handle = cx
        .engine
        .read_rcx()
        .context("GetLargestConsoleWindowSize RCX")?;
    let (columns, rows) = cx.state.console().window_size();
    let packed = console::Coord::new(
        i16::try_from(columns).unwrap_or(i16::MAX),
        i16::try_from(rows).unwrap_or(i16::MAX),
    )
    .to_packed();
    ret_u64(cx.engine, u64::from(packed), "GetLargestConsoleWindowSize")
}

/// `GetNumberOfConsoleMouseButtons`.
pub fn handle_get_number_of_console_mouse_buttons(
    cx: &mut ConsoleCall<'_>,
) -> Result<WinApiHandlerResult> {
    let count_va = cx
        .engine
        .read_rcx()
        .context("GetNumberOfConsoleMouseButtons RCX")?;
    if count_va == 0 {
        return ret_invalid_handle(cx, "GetNumberOfConsoleMouseButtons");
    }
    // Three: xterm-style mouse reporting distinguishes left, middle, right.
    write_guest_u32(cx.engine, count_va, 3)?;
    ret_bool_true(cx.engine, "GetNumberOfConsoleMouseButtons")
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::console::{
        CharInfo, ConsoleState, DEFAULT_OUTPUT_MODE, PRIMARY_BUFFER_HANDLE, ScreenBuffer,
    };

    fn test_state() -> ConsoleState {
        let mut state = ConsoleState {
            buffers: vec![(PRIMARY_BUFFER_HANDLE, ScreenBuffer::new(10, 5))],
            output_modes: vec![(PRIMARY_BUFFER_HANDLE, DEFAULT_OUTPUT_MODE)],
            ..ConsoleState::default()
        };
        // Set a known attribute so we can verify it propagates.
        state.buffer_mut(PRIMARY_BUFFER_HANDLE).unwrap().attributes = 0x1F; // white on blue
        state
    }

    fn cell(state: &ConsoleState, x: i16, y: i16) -> CharInfo {
        state
            .buffer(PRIMARY_BUFFER_HANDLE)
            .and_then(|b| b.index_of(x, y).and_then(|i| b.cells.get(i)))
            .copied()
            .unwrap_or(CharInfo {
                unit: 0,
                attributes: 0,
            })
    }

    #[test]
    fn plain_text_writes_at_cursor() {
        let mut state = test_state();
        fold_text_into_grid(
            &mut state,
            PRIMARY_BUFFER_HANDLE,
            &[u16::from(b'A'), u16::from(b'B'), u16::from(b'C')],
        );
        assert_eq!(cell(&state, 0, 0).unit, u16::from(b'A'));
        assert_eq!(cell(&state, 1, 0).unit, u16::from(b'B'));
        assert_eq!(cell(&state, 2, 0).unit, u16::from(b'C'));
        // Cursor advanced
        assert_eq!(state.buffer(PRIMARY_BUFFER_HANDLE).unwrap().cursor.x, 3);
    }

    #[test]
    fn newline_moves_cursor_to_next_row() {
        let mut state = test_state();
        fold_text_into_grid(&mut state, PRIMARY_BUFFER_HANDLE, &[0x0A]);
        let cursor = state.buffer(PRIMARY_BUFFER_HANDLE).unwrap().cursor;
        assert_eq!(cursor.x, 0);
        assert_eq!(cursor.y, 1);
    }

    #[test]
    fn carriage_return_moves_to_column_zero() {
        let mut state = test_state();
        // Move cursor right first, then CR
        fold_text_into_grid(&mut state, PRIMARY_BUFFER_HANDLE, &[u16::from(b'X')]);
        fold_text_into_grid(&mut state, PRIMARY_BUFFER_HANDLE, &[0x0D]);
        let cursor = state.buffer(PRIMARY_BUFFER_HANDLE).unwrap().cursor;
        assert_eq!(cursor.x, 0);
        assert_eq!(cursor.y, 0);
    }

    #[test]
    fn backspace_moves_cursor_left() {
        let mut state = test_state();
        fold_text_into_grid(&mut state, PRIMARY_BUFFER_HANDLE, &[u16::from(b'A'), 0x08]);
        let cursor = state.buffer(PRIMARY_BUFFER_HANDLE).unwrap().cursor;
        // After writing A at (0,0), cursor is at 1. After BS, at 0.
        assert_eq!(cursor.x, 0);
    }

    #[test]
    fn tab_advances_to_next_stop() {
        let mut state = test_state();
        fold_text_into_grid(&mut state, PRIMARY_BUFFER_HANDLE, &[0x09]);
        let cursor = state.buffer(PRIMARY_BUFFER_HANDLE).unwrap().cursor;
        // Next tab stop is column 8
        assert_eq!(cursor.x, 8);
    }

    #[test]
    fn escape_2j_clears_entire_screen() {
        let mut state = test_state();
        // Write some content first.
        for cell in state
            .buffer_mut(PRIMARY_BUFFER_HANDLE)
            .unwrap()
            .cells
            .iter_mut()
            .take(10)
        {
            cell.unit = u16::from(b'X');
        }
        fold_text_into_grid(
            &mut state,
            PRIMARY_BUFFER_HANDLE,
            &[0x1B, u16::from(b'['), u16::from(b'2'), u16::from(b'J')],
        );
        // All cells should be spaces now.
        let buf = state.buffer(PRIMARY_BUFFER_HANDLE).unwrap();
        assert!(buf.cells.iter().all(|c| c.unit == u16::from(b' ')));
        // The buffer's attribute should be used for the cleared cells.
        assert!(buf.cells.iter().all(|c| c.attributes == 0x1F));
    }

    #[test]
    fn escape_h_moves_cursor_home() {
        let mut state = test_state();
        // Move cursor to (5, 3)
        state.buffer_mut(PRIMARY_BUFFER_HANDLE).unwrap().cursor.x = 5;
        state.buffer_mut(PRIMARY_BUFFER_HANDLE).unwrap().cursor.y = 3;
        fold_text_into_grid(
            &mut state,
            PRIMARY_BUFFER_HANDLE,
            &[0x1B, u16::from(b'['), u16::from(b'H')],
        );
        let cursor = state.buffer(PRIMARY_BUFFER_HANDLE).unwrap().cursor;
        assert_eq!(cursor.x, 0);
        assert_eq!(cursor.y, 0);
    }

    #[test]
    fn escape_single_digit_row_h_moves_cursor_to_row() {
        let mut state = test_state();
        // \033[2H — row 2 (1-based -> y=1), column stays at 0
        fold_text_into_grid(
            &mut state,
            PRIMARY_BUFFER_HANDLE,
            &[0x1B, u16::from(b'['), u16::from(b'2'), u16::from(b'H')],
        );
        let cursor = state.buffer(PRIMARY_BUFFER_HANDLE).unwrap().cursor;
        assert_eq!(cursor.y, 1); // row 2 (1-based) = y=1
        assert_eq!(cursor.x, 0);
    }

    #[test]
    fn text_wrapping_at_eol_moves_to_next_row() {
        let mut state = test_state();
        // Buffer is 10 wide. Write 10 chars to fill row 0.
        let input: Vec<u16> = (0..10_u16).map(|i| u16::from(b'A') + i).collect();
        fold_text_into_grid(&mut state, PRIMARY_BUFFER_HANDLE, &input);
        // After writing char at column 9, cursor.x is 10, which triggers wrap
        let cursor = state.buffer(PRIMARY_BUFFER_HANDLE).unwrap().cursor;
        assert_eq!(cursor.x, 0);
        assert_eq!(cursor.y, 1);
    }

    #[test]
    fn unknown_escape_sequence_is_skipped() {
        let mut state = test_state();
        // Some made-up escape that we don't parse.
        fold_text_into_grid(
            &mut state,
            PRIMARY_BUFFER_HANDLE,
            &[0x1B, u16::from(b'['), u16::from(b'z')],
        );
        // Nothing written to grid; cursor unchanged.
        let cursor = state.buffer(PRIMARY_BUFFER_HANDLE).unwrap().cursor;
        assert_eq!(cursor.x, 0);
        assert_eq!(cursor.y, 0);
    }

    #[test]
    fn regular_characters_use_the_buffer_attribute() {
        let mut state = test_state();
        fold_text_into_grid(&mut state, PRIMARY_BUFFER_HANDLE, &[u16::from(b'Z')]);
        let c = cell(&state, 0, 0);
        assert_eq!(c.attributes, 0x1F);
    }
}
