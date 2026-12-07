//! The console stdin buffer's host-side refill.
//!
//! The buffer itself is [`FileIoState::stdin_bytes`](crate::state::FileIoState)
//! — a file-I/O field — but every *reader* of it is a console call: this is the
//! console's input contract, and ADR-0005 stage 1 put the module that owns
//! `DllId::Console` in charge of it.
//!
//! `ReadFile` on a console handle reaches the same buffer through
//! [`refill_stdin_from_host`], which is why the two operations take
//! `&mut FileIoState` rather than a whole
//! [`WinApiState`](crate::state::WinApiState): the refill never touches another
//! sub-state.

use crate::console::host_term;
use crate::state::FileIoState;

/// Cap for a single host console line fill (safety against huge pastes).
pub(crate) const MAX_HOST_STDIN_LINE: usize = 64 * 1024;

/// Read one line from host stdin (through `\n` or EOF), capped at `max_line`.
///
/// The cap is the caller's policy, not this module's.
///
/// Models Microsoft Learn default console line input (`ENABLE_LINE_INPUT`):
/// `ReadFile` on a console handle does not complete until a carriage return is
/// entered. On Unix hosts we treat `\n` as the line terminator.
///
/// Returns `Ok(None)` on host EOF with no bytes, `Err(())` on a host I/O error.
pub(crate) fn read_host_console_stdin_line(max_line: usize) -> Result<Option<Vec<u8>>, ()> {
    use std::io::Read;

    host_term::leave_raw();
    let mut line_bytes = Vec::with_capacity(256);
    let mut byte = [0_u8; 1];
    let mut stdin = std::io::stdin().lock();
    loop {
        if line_bytes.len() >= max_line {
            break;
        }
        match stdin.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => return Err(()),
        }
        line_bytes.push(byte[0]);
        if byte[0] == b'\n' {
            break;
        }
    }
    if line_bytes.is_empty() {
        Ok(None)
    } else {
        Ok(Some(line_bytes))
    }
}

/// Block on host stdin for one line and store it as the console's input.
///
/// Returns `Ok(true)` if bytes were stored, `Ok(false)` on host EOF, `Err(())`
/// on host I/O failure (the caller sets `ERROR_READ_FAULT`).
pub(crate) fn refill_stdin_from_host(
    file_io: &mut FileIoState,
    max_line: usize,
) -> Result<bool, ()> {
    match read_host_console_stdin_line(max_line) {
        Ok(None) => Ok(false),
        Ok(Some(line)) => {
            file_io.stdin_bytes = line;
            file_io.stdin_cursor = 0;
            Ok(true)
        }
        Err(()) => Err(()),
    }
}

/// With `ENABLE_LINE_INPUT` cleared, a console read completes on the first
/// keystroke: block for it and store the raw bytes.
///
/// Returns false when the terminal closed.
pub(crate) fn refill_stdin_raw(file_io: &mut FileIoState) -> bool {
    /// Enough for several three-byte arrow-key sequences.
    const BURST: usize = 64;
    let mut read_buffer = [0_u8; BURST];
    if !host_term::poll_stdin_ready(-1) {
        return false;
    }
    let read = host_term::read_stdin(&mut read_buffer);
    let Some(bytes) = read_buffer.get(..read).filter(|bytes| !bytes.is_empty()) else {
        return false;
    };
    file_io.stdin_bytes = bytes.to_vec();
    file_io.stdin_cursor = 0;
    true
}
