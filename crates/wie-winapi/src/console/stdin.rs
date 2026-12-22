//! The console stdin buffer's host-side refill.
//!
//! The buffer itself is [`FileIoState::stdin_bytes`](crate::state::FileIoState)
//! — a file-I/O field — but every *reader* of it is a console call: this is the
//! console's input contract, and ADR-0005 stage 1 put the module that owns
//! `DllId::Console` in charge of it.
//!
//! The host can take forever to answer, so it is waited for without the state
//! lock, and only until a Ctrl+C: its handlers run in this process.

use std::collections::VecDeque;
use std::sync::Mutex;

use anyhow::Result;

use crate::console::ctrl::{self, Watch};
use crate::console::host_term;
use crate::{HandlerContext, WinApiHandlerResult};

/// Cap for a single host console line fill (safety against huge pastes).
pub(crate) const MAX_HOST_STDIN_LINE: usize = 64 * 1024;

/// How a wait for host input ended.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum HostInput {
    Bytes(Vec<u8>),
    Eof,
    Failed,
    /// Ctrl+C, or the end of the run, came first.
    Interrupted,
}

/// Bytes read from the host past the end of the line that was asked for.
static READ_AHEAD: Mutex<VecDeque<u8>> = Mutex::new(VecDeque::new());

/// Read one line from host stdin (through `\n` or EOF), capped at `max_line`.
///
/// Models Microsoft Learn default console line input (`ENABLE_LINE_INPUT`):
/// `ReadFile` on a console handle does not complete until a carriage return is
/// entered. On Unix hosts we treat `\n` as the line terminator.
fn read_line(max_line: usize, watch: Watch) -> HostInput {
    host_term::leave_raw();
    let mut ahead = READ_AHEAD.lock().unwrap_or_else(|e| e.into_inner());
    let mut chunk = [0_u8; 4096];
    let mut scanned = 0_usize;
    loop {
        let newline = ahead.iter().skip(scanned).position(|&byte| byte == b'\n');
        scanned = match newline {
            Some(at) => scanned.saturating_add(at).saturating_add(1),
            None => ahead.len(),
        };
        if newline.is_some() || scanned >= max_line {
            return HostInput::Bytes(ahead.drain(..scanned.min(max_line)).collect());
        }
        if !host_term::wait_for_stdin(|| watch.fired()) {
            return HostInput::Interrupted;
        }
        match host_term::try_read_stdin(&mut chunk) {
            Ok(0) if ahead.is_empty() => return HostInput::Eof,
            Ok(0) => return HostInput::Bytes(ahead.drain(..).collect()),
            Ok(count) => ahead.extend(chunk.get(..count).unwrap_or(&[])),
            Err(()) => return HostInput::Failed,
        }
    }
}

/// With `ENABLE_LINE_INPUT` cleared, a console read completes on the first
/// keystroke.
fn read_keys(watch: Watch) -> HostInput {
    /// Enough for several three-byte arrow-key sequences.
    const BURST: usize = 64;
    let mut read_buffer = [0_u8; BURST];
    if !host_term::wait_for_stdin(|| watch.fired()) {
        return HostInput::Interrupted;
    }
    match host_term::read_stdin(&mut read_buffer) {
        0 => HostInput::Eof,
        count => HostInput::Bytes(read_buffer.get(..count).unwrap_or(&[]).to_vec()),
    }
}

/// Wait for host input, put it into the console's buffer, and end the call with
/// `then`. `raw` takes single keys instead of a line.
///
/// As [`HandlerContext::unlocked`]: only as the last step of a handler.
pub(crate) fn refill(
    ctx: &mut HandlerContext<'_>,
    raw: bool,
    then: fn(&mut HandlerContext<'_>, HostInput) -> Result<WinApiHandlerResult>,
) -> Result<WinApiHandlerResult> {
    let watch = ctx.state.process.ctrl.watch();
    ctx.unlocked(
        move |_engine| {
            if raw {
                read_keys(watch)
            } else {
                read_line(MAX_HOST_STDIN_LINE, watch)
            }
        },
        move |ctx, input| {
            match &input {
                HostInput::Bytes(bytes) => {
                    ctx.state.file_io.stdin_bytes.clone_from(bytes);
                    ctx.state.file_io.stdin_cursor = 0;
                }
                // Now, so that the guest's next read is not cut short by the
                // same Ctrl+C.
                HostInput::Interrupted => ctrl::poll(ctx.engine, ctx.state),
                HostInput::Eof | HostInput::Failed => {}
            }
            then(ctx, input)
        },
    )
}

/// Run `then`, which reads records of the console handle in RCX, once the
/// terminal has input or something else a console record
/// tells about; again and again until then.
///
/// As [`HandlerContext::unlocked`]: only as the last step of a handler.
pub(crate) fn wait_for_records(
    ctx: &mut HandlerContext<'_>,
    then: fn(&mut HandlerContext<'_>) -> Result<WinApiHandlerResult>,
) -> Result<WinApiHandlerResult> {
    if ctx.engine.read_rcx()? != crate::kernel32::FAKE_STDIN_HANDLE {
        return then(ctx);
    }
    let console = ctx.state.console();
    super::pump::ensure_input_ready(console);
    let _added = super::pump::pump(console, 0);
    if !host_term::is_tty() || !console.pending_input.is_empty() {
        return then(ctx);
    }
    ctx.state.flush_console();
    let watch = ctx.state.process.ctrl.watch();
    ctx.unlocked(
        move |_engine| host_term::wait_for_stdin(|| watch.fired() || host_term::record_pending()),
        move |ctx, ready| {
            if ready {
                return then(ctx);
            }
            ctrl::poll(ctx.engine, ctx.state);
            // The threads the poll started need the runtime, and the guest
            // still has no record: leave the handler and run it again.
            let queue = std::sync::Arc::new(crate::pthread::WakeQueue::default());
            let observed = queue.observe();
            let now = Some(std::time::Instant::now());
            Err(crate::kernel32::os_floor::park_until(
                ctx.state, &queue, observed, now,
            ))
        },
    )
}
